//! Slack's documented Block Kit limits, checked before a message is sent so a message Slack
//! would refuse fails in the code that sends it, and in tests.

use super::Message;
use super::blocks::{Block, Button, Choices, Confirm, Context, Control, Image, Kind, Picker, Section, Target};
use super::interaction::Encoded;
use crate::Result;

impl Message {
    /// Check the message against Slack's limits.
    pub(crate) fn check(&self) -> Result<()> {
        let mut check = Check {
            place: "the message".into(),
            problems: Vec::new(),
        };
        if self.text.is_empty() {
            check.fail("has no text");
        }
        if self.blocks.len() > 50 {
            check.fail(format!("has {} blocks; Slack allows 50", self.blocks.len()));
        }
        for (index, block) in self.blocks.iter().enumerate() {
            check.block(index + 1, block);
        }

        match check.problems.as_slice() {
            [] => Ok(()),
            problems => Err(crate::error::fail(format!(
                "the Slack message can't be sent: {}",
                problems.join("; ")
            ))),
        }
    }
}

struct Check {
    place: String,
    problems: Vec<String>,
}

impl Check {
    fn block(&mut self, number: usize, block: &Block) {
        let kind = match &block.0 {
            Kind::Header(_) => "header",
            Kind::Section(_) => "section",
            Kind::Divider => "divider",
            Kind::Image(_) => "image",
            Kind::Context(_) => "context",
            Kind::Actions(_) => "actions",
            Kind::Json(_) => "JSON",
        };
        self.place = format!("block {number} ({kind})");
        match &block.0 {
            Kind::Header(text) => self.length("text", text, 150),
            Kind::Section(section) => self.section(section),
            Kind::Image(image) => self.image(image),
            Kind::Context(elements) => {
                self.count("elements", elements.len(), 1, 10);
                for element in elements {
                    match &element.0 {
                        Context::Text(text) => self.length("text", text.as_str(), 3000),
                        Context::Image(image) => self.element_image(image),
                    }
                }
            }
            Kind::Actions(elements) => {
                self.count("elements", elements.len(), 1, 25);
                for element in elements {
                    if let Control::Image(_) = element.0 {
                        self.fail("has an image; images go in sections and context blocks");
                    }
                    self.element(&element.0);
                }
            }
            Kind::Divider | Kind::Json(_) => {}
        }
    }

    fn section(&mut self, section: &Section) {
        if section.text.is_none() && section.fields.is_empty() {
            self.fail("needs text or fields");
        }
        if let Some(text) = &section.text {
            self.length("text", text.as_str(), 3000);
        }
        if section.fields.len() > 10 {
            self.fail(format!("has {} fields; Slack allows 10", section.fields.len()));
        }
        for field in &section.fields {
            self.length("a field", field.as_str(), 2000);
        }
        if let Some(accessory) = &section.accessory {
            self.element(accessory);
        }
    }

    fn element(&mut self, element: &Control) {
        match element {
            Control::Button(button) => self.button(button),
            Control::Select(select) => self.choices("a menu", select, 100),
            Control::Overflow(overflow) => self.choices("an overflow menu", overflow, 5),
            Control::Users(picker) | Control::Conversations(picker) => self.picker(picker),
            Control::Image(image) => self.element_image(image),
        }
    }

    fn button(&mut self, button: &Button) {
        self.length("a button's label", &button.label, 75);
        match &button.target {
            Target::Link(url) => self.length("a button's URL", url, 3000),
            Target::Action(action) => self.action("a button's action", action, action.json(), 2000),
        }
        if let Some(confirm) = &button.confirm {
            self.confirm(confirm);
        }
    }

    fn choices(&mut self, what: &str, choices: &Choices, most: usize) {
        if let Some(placeholder) = &choices.placeholder {
            self.length("a menu's placeholder", placeholder, 150);
        }
        self.count(&format!("{what}'s options"), choices.options.len(), 1, most);
        for (label, action) in &choices.options {
            self.length("an option's label", label, 75);
            self.action("an option's action", action, action.json(), 150);
        }
    }

    fn picker(&mut self, picker: &Picker) {
        self.length("a menu's placeholder", &picker.placeholder, 150);
        self.action("a menu's action", &picker.action, &picker.action_id(), 255);
    }

    fn confirm(&mut self, confirm: &Confirm) {
        self.length("a confirmation's title", &confirm.title, 100);
        self.length("a confirmation's text", &confirm.text, 300);
        self.length("a confirmation's button", &confirm.confirm, 30);
        self.length("a confirmation's button", &confirm.deny, 30);
    }

    fn image(&mut self, image: &Image) {
        self.length("the image URL", &image.url, 3000);
        self.length("the alternative text", &image.alt_text, 2000);
        if let Some(title) = &image.title {
            self.length("the title", title, 2000);
        }
    }

    fn element_image(&mut self, image: &Image) {
        self.image(image);
        if image.title.is_some() {
            self.fail("has an image with a title; only image blocks have titles");
        }
    }

    /// Check an action, which serializes into what the element carries.
    fn action(&mut self, what: &str, action: &Encoded, carried: &str, most: usize) {
        match action.error() {
            Some(error) => self.fail(format!(
                "has an action `{}` that couldn't be serialized: {error}",
                action.name
            )),
            None => self.limit(what, carried, most, ", so keep an action's fields to IDs"),
        }
    }

    fn length(&mut self, what: &str, text: &str, most: usize) {
        self.limit(what, text, most, "");
    }

    fn limit(&mut self, what: &str, text: &str, most: usize, advice: &str) {
        let length = text.chars().count();
        if length > most {
            self.fail(format!(
                "{what} has {} characters; Slack allows {}{advice}",
                thousands(length),
                thousands(most)
            ));
        }
    }

    fn count(&mut self, what: &str, count: usize, least: usize, most: usize) {
        if !(least..=most).contains(&count) {
            self.fail(format!("has {count} {what}; Slack allows {least} to {most}"));
        }
    }

    fn fail(&mut self, problem: impl std::fmt::Display) {
        self.problems.push(format!("{}: {problem}", self.place));
    }
}

/// `3214` as `3,214`.
fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }

    grouped
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::slack::Button;

    #[derive(Serialize, Deserialize)]
    struct Note {
        text: String,
    }

    #[laravel_rust_queue_macros::slack_action(name = "tests.check.note")]
    impl Note {
        async fn handle(self) {}
    }

    #[test]
    fn only_oversized_actions_are_told_to_carry_ids() {
        let message = Message::new("Notes").actions([
            Button::action("x".repeat(76), Note { text: "short".into() }),
            Button::action("Save", Note { text: "x".repeat(2000) }),
        ]);

        let error = message.check().unwrap_err().to_string();

        assert!(
            error.contains("a button's label has 76 characters; Slack allows 75; "),
            "{error}"
        );
        assert!(
            error.contains(
                "a button's action has 2,011 characters; Slack allows 2,000, so keep an action's fields to IDs"
            ),
            "{error}"
        );
    }
}
