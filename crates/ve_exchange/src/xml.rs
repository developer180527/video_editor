//! Writing XML, and the little it takes to read it.

use roxmltree::Node;

/// XML being written, indented.
pub struct Xml {
    pub out: String,
    open: Vec<&'static str>,
}

fn escaped(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\n' | '\t' => o.push(c),
            // Not allowed in XML at all.
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => o.push(c),
        }
    }
    o
}

impl Xml {
    pub fn new(doctype: &str) -> Xml {
        Xml { out: format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE {doctype}>\n"), open: Vec::new() }
    }

    fn start(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        self.out.push_str(&"  ".repeat(self.open.len()));
        self.out.push('<');
        self.out.push_str(tag);
        for (k, v) in attrs {
            // (A line break in an attribute would come back as a space.)
            self.out.push_str(&format!(" {k}=\"{}\"", escaped(v).replace('\n', "&#10;")));
        }
    }

    pub fn open(&mut self, tag: &'static str, attrs: &[(&str, &str)]) {
        self.start(tag, attrs);
        self.out.push_str(">\n");
        self.open.push(tag);
    }

    pub fn close(&mut self) {
        let tag = self.open.pop().expect("an open element");
        self.out.push_str(&format!("{}</{tag}>\n", "  ".repeat(self.open.len())));
    }

    pub fn leaf(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        self.start(tag, attrs);
        self.out.push_str("/>\n");
    }

    /// `inner` alone in `outer`, with no space between that would count as
    /// text.
    pub fn inline(&mut self, outer: &str, inner: &str, attrs: &[(&str, &str)], text: &str) {
        let (from, pad) = (self.out.len(), "  ".repeat(self.open.len()));
        self.text(inner, attrs, text);
        let line = self.out.split_off(from);
        self.out.push_str(&format!("{pad}<{outer}>{}</{outer}>\n", line.trim_start().trim_end_matches('\n')));
    }

    pub fn text(&mut self, tag: &str, attrs: &[(&str, &str)], text: impl std::fmt::Display) {
        self.start(tag, attrs);
        self.out.push_str(&format!(">{}</{tag}>\n", escaped(&text.to_string())));
    }
}

/// `s` as a document; ours to say what is wrong in words.
pub fn parse(s: &str) -> Result<roxmltree::Document<'_>, String> {
    // (Both kinds of file begin with a DOCTYPE.)
    let o = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    roxmltree::Document::parse_with_options(s, o).map_err(|e| format!("The file is damaged: {e}"))
}

pub fn child<'a, 'i>(n: Node<'a, 'i>, tag: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name(tag))
}

/// The text of `n`'s child `tag`.
pub fn text<'a>(n: Node<'a, '_>, tag: &str) -> Option<&'a str> {
    child(n, tag).and_then(|c| c.text()).map(str::trim)
}

pub fn number(n: Node, tag: &str) -> Option<f64> {
    text(n, tag)?.parse().ok()
}
