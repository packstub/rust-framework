//! Turns the HTML of an email's text render into its plain text body.
//!
//! The input is the markup that [`Message::view`](super::Message::view) renders for the text body:
//! the mail components' simple markup, and the application's own HTML around it. It parses that
//! markup leniently into a small tree, then writes each element as text: paragraphs separated by
//! blank lines, links as `text: url`, headings underlined, quotes indented, list items with
//! markers, and data tables as rows of cells. It reads layout tables, marked
//! `role="presentation"`, as plain blocks. Entities decode once, at the end of parsing, so values
//! the view escaped come out as written.

use crate::html::{decode, start_tag};

/// The plain text version of an email's HTML.
pub(super) fn from_html(html: &str) -> String {
    blocks(&parse(html)).join("\n\n")
}

enum Node {
    Element(Element),
    Text(String),
}

struct Element {
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<Node>,
}

impl Element {
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(attribute, _)| attribute == name)
            .map(|(_, value)| value.as_str())
    }
}

const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
];

const SKIPPED: [&str; 6] = ["head", "script", "style", "template", "title", "noscript"];

/// Tags that close an open tag of the same name, as a second `<li>` closes the first.
const SELF_CLOSING_SIBLINGS: [&str; 6] = ["p", "li", "tr", "td", "th", "option"];

fn parse(html: &str) -> Vec<Node> {
    let mut stack: Vec<Element> = vec![Element {
        name: String::new(),
        attributes: Vec::new(),
        children: Vec::new(),
    }];
    let close = |stack: &mut Vec<Element>| {
        let element = stack.pop().expect("the root is never closed");
        stack
            .last_mut()
            .expect("the root is never closed")
            .children
            .push(Node::Element(element));
    };

    let mut rest = html;
    while !rest.is_empty() {
        let Some(start) = rest.find('<') else {
            push_text(&mut stack, rest);
            break;
        };
        push_text(&mut stack, &rest[..start]);
        rest = &rest[start..];

        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.find('>').map_or("", |end| &rest[end + 1..]);
        } else if let Some(tag) = rest.strip_prefix("</") {
            let end = tag.find('>').unwrap_or(tag.len());
            let name = tag[..end].trim().to_ascii_lowercase();
            rest = tag.get(end + 1..).unwrap_or("");
            if let Some(open) = stack.iter().rposition(|element| element.name == name)
                && open > 0
            {
                while stack.len() > open {
                    close(&mut stack);
                }
            }
        } else if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            let (tag, after) = start_tag(&rest[1..]);
            rest = after;
            if SKIPPED.contains(&tag.name.as_str()) {
                if !tag.self_closed {
                    rest = skip_contents(rest, &tag.name);
                }
                continue;
            }
            let element = Element {
                name: tag.name,
                attributes: tag.attributes,
                children: Vec::new(),
            };
            if SELF_CLOSING_SIBLINGS.contains(&element.name.as_str())
                && stack.last().is_some_and(|open| open.name == element.name)
            {
                close(&mut stack);
            }
            if tag.self_closed || VOID.contains(&element.name.as_str()) {
                stack
                    .last_mut()
                    .expect("the root is never closed")
                    .children
                    .push(Node::Element(element));
            } else {
                stack.push(element);
            }
        } else {
            push_text(&mut stack, "<");
            rest = &rest[1..];
        }
    }

    while stack.len() > 1 {
        close(&mut stack);
    }
    stack.pop().expect("the root is never closed").children
}

fn push_text(stack: &mut [Element], text: &str) {
    if !text.is_empty() {
        let parent = stack.last_mut().expect("the root is never closed");
        parent.children.push(Node::Text(decode(text)));
    }
}

/// Skip an element whose contents never show, such as `<style>`, through its end tag.
fn skip_contents<'a>(html: &'a str, name: &str) -> &'a str {
    let closing = format!("</{name}");
    let lower = html.to_ascii_lowercase();
    lower
        .find(&closing)
        .and_then(|start| html[start..].find('>').map(|end| &html[start + end + 1..]))
        .unwrap_or("")
}

const BLOCKS: [&str; 26] = [
    "address",
    "article",
    "aside",
    "body",
    "center",
    "dd",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "form",
    "header",
    "html",
    "main",
    "nav",
    "p",
    "section",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
];

/// Writes elements as text: finished blocks, and the inline text of the block being written.
#[derive(Default)]
struct Writer {
    blocks: Vec<String>,
    line: String,
}

impl Writer {
    fn children(&mut self, nodes: &[Node]) {
        for node in nodes {
            match node {
                Node::Text(text) => self.text(text),
                Node::Element(element) => self.element(element),
            }
        }
    }

    /// Add inline text, collapsing whitespace as HTML does.
    fn text(&mut self, text: &str) {
        for (index, word) in text.split(|c: char| c.is_whitespace()).enumerate() {
            if index > 0 && !self.line.is_empty() && !self.line.ends_with([' ', '\n']) {
                self.line.push(' ');
            }
            self.line.push_str(word);
        }
    }

    fn element(&mut self, element: &Element) {
        match element.name.as_str() {
            "br" => self.line.push('\n'),
            "hr" => self.block("---".to_owned()),
            "img" => {
                if let Some(alt) = element.attribute("alt").filter(|alt| !alt.trim().is_empty()) {
                    self.text(alt);
                }
            }
            "a" => self.link(element),
            "h1" | "h2" => {
                let title = inline(&element.children);
                let rule = if element.name == "h1" { '=' } else { '-' };
                let underline = rule.to_string().repeat(title.chars().count());
                self.block(format!("{title}\n{underline}"));
            }
            "h3" | "h4" | "h5" | "h6" => self.block(inline(&element.children)),
            "blockquote" => {
                let quoted = blocks(&element.children);
                for block in quoted {
                    self.block(indent(&block, "    ", "    "));
                }
            }
            "ul" | "ol" => self.list(element),
            "li" => self.block(format!("- {}", blocks(&element.children).join("\n"))),
            "pre" => {
                self.flush();
                let text = raw_text(&element.children);
                let text = text.trim_matches('\n');
                if !text.is_empty() {
                    self.blocks.push(text.to_owned());
                }
            }
            "table" if element.attribute("role") != Some("presentation") => self.table(element),
            name if BLOCKS.contains(&name) => {
                self.flush();
                self.children(&element.children);
                self.flush();
            }
            _ => self.children(&element.children),
        }
    }

    /// Write a link as `text: url`, or just one of them when that says it all.
    fn link(&mut self, element: &Element) {
        let text = inline(&element.children);
        let href = element.attribute("href").map(str::trim).unwrap_or_default();
        let shown = href.strip_prefix("mailto:").unwrap_or(href);
        let linked = !href.is_empty() && !href.starts_with('#') && !href.starts_with("javascript:");

        let written = if !linked || text == shown {
            text
        } else if text.is_empty() {
            shown.to_owned()
        } else {
            format!("{text}: {shown}")
        };
        self.text(&written);
    }

    fn list(&mut self, element: &Element) {
        let ordered = element.name == "ol";
        let items: Vec<String> = element
            .children
            .iter()
            .filter_map(|node| match node {
                Node::Element(item) if item.name == "li" => Some(item),
                _ => None,
            })
            .enumerate()
            .map(|(index, item)| {
                let marker = if ordered {
                    format!("{}. ", index + 1)
                } else {
                    "- ".to_owned()
                };
                let continuation = " ".repeat(marker.len());
                indent(&blocks(&item.children).join("\n"), &marker, &continuation)
            })
            .filter(|item| !item.trim().is_empty())
            .collect();
        if !items.is_empty() {
            self.block(items.join("\n"));
        }
    }

    /// Write a data table as one line per row, with its cells separated by `|`.
    fn table(&mut self, element: &Element) {
        let mut rows = Vec::new();
        collect_rows(&element.children, &mut rows);
        let lines: Vec<String> = rows
            .iter()
            .map(|cells| cells.join(" | "))
            .filter(|line| !line.trim().is_empty())
            .collect();
        if !lines.is_empty() {
            self.block(lines.join("\n"));
        }
    }

    fn block(&mut self, text: String) {
        self.flush();
        if !text.trim().is_empty() {
            self.blocks.push(text);
        }
    }

    /// Finish the inline text being written as a block.
    fn flush(&mut self) {
        let lines: Vec<&str> = self.line.split('\n').map(str::trim).collect();
        let text = lines.join("\n");
        let text = text.trim_matches('\n');
        if !text.is_empty() {
            self.blocks.push(text.to_owned());
        }
        self.line.clear();
    }
}

/// The blocks that nodes write on their own, as inside a quote or a list item.
fn blocks(nodes: &[Node]) -> Vec<String> {
    let mut writer = Writer::default();
    writer.children(nodes);
    writer.flush();
    writer.blocks
}

/// The text that nodes write, on one line, as inside a link or a heading.
fn inline(nodes: &[Node]) -> String {
    let text = blocks(nodes).join(" ");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn raw_text(nodes: &[Node]) -> String {
    nodes
        .iter()
        .map(|node| match node {
            Node::Text(text) => text.clone(),
            Node::Element(element) if element.name == "br" => "\n".to_owned(),
            Node::Element(element) => raw_text(&element.children),
        })
        .collect()
}

fn collect_rows(nodes: &[Node], rows: &mut Vec<Vec<String>>) {
    for node in nodes {
        let Node::Element(element) = node else { continue };
        match element.name.as_str() {
            "tr" => rows.push(
                element
                    .children
                    .iter()
                    .filter_map(|cell| match cell {
                        Node::Element(cell) if matches!(cell.name.as_str(), "td" | "th") => {
                            Some(inline(&cell.children))
                        }
                        _ => None,
                    })
                    .collect(),
            ),
            "thead" | "tbody" | "tfoot" => collect_rows(&element.children, rows),
            _ => {}
        }
    }
}

/// Prefix a block's first line with `first`, and its other lines with `rest`.
fn indent(block: &str, first: &str, rest: &str) -> String {
    block
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let prefix = if index == 0 { first } else { rest };
            if line.is_empty() {
                prefix.trim_end().to_owned()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::from_html;

    #[test]
    fn paragraphs_links_and_headings() {
        let text = from_html(
            "<h1>Your order\n shipped</h1><p>Hi <b>Taylor</b>,\n   order #42 is on its way.</p>\
             <p><a href=\"https://acme.test/track\">Track your order</a></p>\
             <p>Questions? <a href=\"mailto:help@acme.test\">help@acme.test</a> or \
             <a href=\"https://acme.test\">https://acme.test</a></p>",
        );

        assert_eq!(
            text,
            "Your order shipped\n==================\n\n\
             Hi Taylor, order #42 is on its way.\n\n\
             Track your order: https://acme.test/track\n\n\
             Questions? help@acme.test or https://acme.test"
        );
    }

    #[test]
    fn escaped_values_decode_once_and_markup_inside_them_stays_text() {
        let text =
            from_html("<p>Q&amp;A with &lt;b&gt;Ann&lt;/b&gt; &copy; Acme&nbsp;Inc &amp;amp; &#x1F600; &bogus;</p>");

        assert_eq!(text, "Q&A with <b>Ann</b> © Acme Inc &amp; 😀 &bogus;");
    }

    #[test]
    fn layout_tables_are_blocks_and_data_tables_are_rows() {
        let text = from_html(
            "<table role=\"presentation\"><tr><td>Acme</td></tr><tr><td>Body</td></tr></table>\
             <table><thead><tr><th>Item</th><th>Price</th></tr></thead>\
             <tbody><tr><td>Mug<td>$12</tr><tr><td>Tee</td><td>$20</td></tr></tbody></table>",
        );

        assert_eq!(text, "Acme\n\nBody\n\nItem | Price\nMug | $12\nTee | $20");
    }

    #[test]
    fn quotes_lists_breaks_and_preformatted_text() {
        let text = from_html(
            "<blockquote><p>Arriving Friday</p><p>Signed for</p></blockquote>\
             <ul><li>One<li>Two</ul><ol><li>First</li><li><p>Second</p><p>more</p></li></ol>\
             <p>Line one<br>Line two</p><pre>  keep\n    this</pre><hr>",
        );

        assert_eq!(
            text,
            "    Arriving Friday\n\n    Signed for\n\n\
             - One\n- Two\n\n\
             1. First\n2. Second\n   more\n\n\
             Line one\nLine two\n\n  keep\n    this\n\n---"
        );
    }

    #[test]
    fn heads_styles_scripts_comments_and_images_without_alt_text_disappear() {
        let text = from_html(
            "<!DOCTYPE html><html><head><title>Acme</title><style>p { color: red; }</style></head>\
             <body><!-- hidden --><script>alert(1)</script><img src=\"a.png\"><img src=\"b.png\" alt=\"Logo\">\
             <p>Shown</p></body></html>",
        );

        assert_eq!(text, "Logo\n\nShown");
    }

    #[test]
    fn broken_markup_still_gives_its_text() {
        assert_eq!(
            from_html("<p>Open <b>bold</p><p>Next</i> 3 < 4 <"),
            "Open bold\n\nNext 3 < 4 <"
        );
        assert_eq!(from_html("<a href='https://acme.test'"), "https://acme.test");
    }
}
