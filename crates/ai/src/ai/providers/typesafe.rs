//! TypeSafe Jev classification and the System One questions and answers shared with other providers.

use std::collections::BTreeMap;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{TimeLimit, map_http_error};
use crate::ai::classification::{
    BooleanAnswer, ChoiceAnswer, ClassificationAnswer, ClassificationAnswers, ClassificationProviderResponse,
    ClassificationRequest, Question, ScoreAnswer,
};
use crate::ai::config::TypeSafe;
use crate::ai::error::{ProviderError, UnsupportedAttachment};
use crate::ai::message::{AttachmentSource, Usage};
use crate::ai::provider::ClassificationProvider;
use crate::http::client;
use crate::{Error, Result};

pub(crate) struct TypeSafeProvider {
    name: String,
    config: TypeSafe,
}

impl TypeSafeProvider {
    pub(crate) fn new(name: &str, config: TypeSafe) -> Self {
        Self {
            name: name.to_owned(),
            config,
        }
    }

    fn api_key(&self) -> Result<&str> {
        self.config.api_key.as_deref().filter(|k| !k.is_empty()).ok_or_else(|| {
            Error::msg(format!(
                "AI provider `{}` has no `TYPESAFE_API_KEY` configured",
                self.name
            ))
        })
    }
}

impl ClassificationProvider for TypeSafeProvider {
    fn classify<'a>(
        &'a self,
        request: &'a ClassificationRequest,
    ) -> BoxFuture<'a, Result<ClassificationProviderResponse>> {
        Box::pin(async move {
            let api_key = self.api_key()?;
            let base = self.config.base_url.trim_end_matches('/');
            let mut req = client::post(format!("{base}/systemone"));
            let mut body = classification_body(&self.name, request)?;
            if request.input.is_multimodal() {
                let mut assets = Map::new();
                let mut references = Vec::new();
                for attachment in request.input.attachments() {
                    let AttachmentSource::Base64 { data } = &attachment.source else {
                        return Err(UnsupportedAttachment::unprocessable(
                            &self.name,
                            "TypeSafe does not support remote image URLs. Attach the file contents instead.",
                        ));
                    };
                    let format = match attachment.media_type.as_str() {
                        "image/png" => "png",
                        "image/jpeg" | "image/jpg" => "jpg",
                        _ => {
                            return Err(UnsupportedAttachment::unprocessable(
                                &self.name,
                                "TypeSafe requires a PNG or JPEG image.",
                            ));
                        }
                    };
                    let reference = crate::str::uuid().to_string();
                    assets.insert(
                        reference.clone(),
                        json!({"type": "image", "format": format, "data_base64": data}),
                    );
                    references.push(reference);
                }
                let input = body["state"].take();
                body["state"] = json!({"input": input, "images": references});
                body["assets"] = Value::Object(assets);
                req = req.header("TypeSafe-Danger-Zone-Images", "true");
            }
            send_classification_request(&self.name, req, api_key, &self.config.headers, request, body).await
        })
    }
}

pub(crate) async fn send_classification_request(
    provider: &str,
    req: client::PendingRequest,
    api_key: &str,
    provider_headers: &BTreeMap<String, String>,
    request: &ClassificationRequest,
    body: Value,
) -> Result<ClassificationProviderResponse> {
    let mut req = req.header("authorization", format!("Bearer {api_key}")).json(body);
    for (name, value) in provider_headers {
        req = req.header(name, value);
    }
    for (name, value) in &request.headers {
        req = req.header(name, value);
    }
    if let Some(timeout) = request.timeout {
        req = req.time_limit(timeout);
    }

    let response = req.await?;
    if !response.successful() {
        return Err(map_http_error(provider, Some(api_key), &response));
    }

    let payload: Value = response.json().map_err(|error| {
        Error::from(ProviderError::new(
            provider,
            Some(response.status().as_u16()),
            format!("invalid classification response JSON: {error}"),
            false,
        ))
    })?;

    parse_classification_response(provider, &request.model, &request.questions, &payload)
}

pub(crate) fn classification_body(provider: &str, request: &ClassificationRequest) -> Result<Value> {
    let count = request.input.attachments().len();
    if count > 32 {
        return Err(ProviderError::new(
            provider,
            None,
            format!("AI provider `{provider}` accepts at most 32 images per classification request (got {count})"),
            false,
        )
        .into());
    }
    let mut body = request.provider_options.clone();
    body.insert("model".into(), json!(request.model));

    let state = request
        .input
        .state_value()
        .unwrap_or_else(|| Value::String(String::new()));
    body.insert("state".into(), state);

    body.insert("questions".into(), encode_questions(&request.questions));
    Ok(Value::Object(body))
}

/// Encode `questions` into the standard System One `questions` JSON map (`noul`, `choice`, `score`).
pub(crate) fn encode_questions(questions: &[(String, Question)]) -> Value {
    let mut map = Map::new();
    for (key, question) in questions {
        let entry = match question {
            Question::Boolean {
                instructions,
                true_description,
                false_description,
            } => {
                let mut q = Map::new();
                q.insert("type".into(), json!("noul"));
                q.insert("instructions".into(), json!(instructions));
                if true_description.is_some() || false_description.is_some() {
                    let mut criteria = Map::new();
                    if let Some(desc) = true_description {
                        criteria.insert("true".into(), json!(desc));
                    }
                    if let Some(desc) = false_description {
                        criteria.insert("false".into(), json!(desc));
                    }
                    q.insert("criteria".into(), Value::Object(criteria));
                }
                Value::Object(q)
            }
            Question::Choice { instructions, options } => {
                let mut criteria = Map::new();
                for option in options {
                    criteria.insert(
                        option.key.clone(),
                        json!(option.description.as_deref().unwrap_or(option.key.as_str())),
                    );
                }
                json!({
                    "type": "choice",
                    "instructions": instructions,
                    "criteria": criteria,
                })
            }
            Question::Score { instructions, levels } => {
                json!({
                    "type": "score",
                    "instructions": instructions,
                    "criteria": levels,
                })
            }
        };
        map.insert(key.clone(), entry);
    }
    Value::Object(map)
}

/// Parse a classification response payload from Cloudflare Clef 2, TypeSafe Jev, or Gemini
/// Decisions API.
pub(crate) fn parse_classification_response(
    provider: &str,
    requested_model: &str,
    questions: &[(String, Question)],
    payload: &Value,
) -> Result<ClassificationProviderResponse> {
    let usage = payload.get("usage").and_then(classification_usage);
    let answers = parse_answers(questions, payload).map_err(|message| {
        let mut error = ProviderError::new(provider, None, message, false);
        error.usage = usage.clone();
        error
    })?;

    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .unwrap_or(requested_model)
        .to_owned();

    Ok(ClassificationProviderResponse {
        answers,
        usage: usage.unwrap_or_default(),
        model,
    })
}

fn classification_usage(usage: &Value) -> Option<Usage> {
    let input = usage
        .get("input_tokens")
        .or_else(|| usage.get("total_input_tokens"))
        .or_else(|| usage.get("prompt_tokens"))
        .or_else(|| usage.get("total_tokens"))
        .and_then(Value::as_u64);
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("total_output_tokens"))
        .and_then(Value::as_u64);
    input.or(output)?;
    Some(Usage {
        input_tokens: input.unwrap_or_default(),
        output_tokens: output.unwrap_or_default(),
        ..Usage::default()
    })
}

fn parse_answers(questions: &[(String, Question)], payload: &Value) -> Result<ClassificationAnswers, String> {
    let answers = payload
        .get("answers")
        .and_then(Value::as_object)
        .ok_or("classification response missing `answers` object")?;
    let mut parsed = ClassificationAnswers::new();
    for (key, question) in questions {
        let raw = answers
            .get(key)
            .ok_or_else(|| format!("classification response missing answer for question `{key}`"))?;
        let answer = match question {
            Question::Boolean { .. } => parse_boolean_answer(key, raw)?,
            Question::Choice { .. } => parse_choice_answer(key, raw)?,
            Question::Score { levels, .. } => parse_score_answer(key, levels, raw)?,
        };
        parsed.insert(key.clone(), answer);
    }
    Ok(parsed)
}

fn parse_boolean_answer(key: &str, raw: &Value) -> Result<ClassificationAnswer, String> {
    let probability = raw
        .get("noul")
        .or_else(|| raw.get("probability"))
        .or_else(|| raw.get("value"))
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("boolean answer `{key}` missing numeric `noul` / `probability` field"))?;
    let confidence = raw.get("confidence").and_then(Value::as_f64);
    Ok(ClassificationAnswer::Boolean(BooleanAnswer::new(
        probability,
        confidence,
    )))
}

fn parse_choice_answer(key: &str, raw: &Value) -> Result<ClassificationAnswer, String> {
    let choice = raw
        .get("choice")
        .or_else(|| raw.get("value"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("choice answer `{key}` missing string `choice` field"))?
        .to_owned();

    let mut probabilities = BTreeMap::new();
    if let Some(obj) = raw.get("probabilities").and_then(Value::as_object) {
        for (option, value) in obj {
            if let Some(p) = value.as_f64() {
                probabilities.insert(option.clone(), p);
            }
        }
    }

    let probability = probabilities
        .get(&choice)
        .copied()
        .or_else(|| raw.get("probability").and_then(Value::as_f64))
        .unwrap_or(0.0);
    let confidence = raw.get("confidence").and_then(Value::as_f64).unwrap_or(probability);

    Ok(ClassificationAnswer::Choice(ChoiceAnswer {
        choice,
        probability,
        confidence,
        probabilities,
    }))
}

fn parse_score_answer(key: &str, requested_levels: &[String], raw: &Value) -> Result<ClassificationAnswer, String> {
    let score = raw
        .get("score")
        .or_else(|| raw.get("value"))
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("score answer `{key}` missing numeric `score` field"))?;

    let probabilities = parse_indexed_f64_list(raw.get("probabilities"), requested_levels);
    let legend = parse_indexed_string_list(raw.get("legend"), requested_levels);
    let confidence = raw
        .get("confidence")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| probabilities.iter().copied().fold(0.0_f64, f64::max));

    Ok(ClassificationAnswer::Score(ScoreAnswer {
        score,
        confidence,
        probabilities,
        legend,
    }))
}

fn parse_indexed_f64_list(value: Option<&Value>, requested_levels: &[String]) -> Vec<f64> {
    let Some(value) = value else {
        return Vec::new();
    };
    if let Some(array) = value.as_array() {
        return array.iter().filter_map(Value::as_f64).collect();
    }
    if let Some(obj) = value.as_object() {
        // Cloudflare Clef 2 keys score probabilities by zero-based string index ("0", "1", "2").
        let mut indexed: Vec<(usize, f64)> = obj
            .iter()
            .filter_map(|(k, v)| Some((k.parse::<usize>().ok()?, v.as_f64()?)))
            .collect();
        if !indexed.is_empty() {
            indexed.sort_by_key(|(idx, _)| *idx);
            return indexed.into_iter().map(|(_, p)| p).collect();
        }
        // Fallback: some providers key probabilities by level label.
        if !requested_levels.is_empty() {
            let by_label: Vec<f64> = requested_levels
                .iter()
                .filter_map(|label| obj.get(label).and_then(Value::as_f64))
                .collect();
            if by_label.len() == requested_levels.len() {
                return by_label;
            }
        }
    }
    Vec::new()
}

fn parse_indexed_string_list(value: Option<&Value>, requested_levels: &[String]) -> Vec<String> {
    let Some(value) = value else {
        return requested_levels.to_vec();
    };
    if let Some(array) = value.as_array() {
        let items: Vec<String> = array.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        if !items.is_empty() {
            return items;
        }
    }
    if let Some(obj) = value.as_object() {
        let mut indexed: Vec<(usize, String)> = obj
            .iter()
            .filter_map(|(k, v)| Some((k.parse::<usize>().ok()?, v.as_str()?.to_owned())))
            .collect();
        if !indexed.is_empty() {
            indexed.sort_by_key(|(idx, _)| *idx);
            return indexed.into_iter().map(|(_, s)| s).collect();
        }
    }
    requested_levels.to_vec()
}
