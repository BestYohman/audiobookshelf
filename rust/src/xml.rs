//! A small tree of an XML file, for the few kinds of files that are read here.
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

#[derive(Debug, Default)]
pub struct Node {
    /// With its prefix, such as "dc:title"
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Node>,
    pub text: String,
}

fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

impl Node {
    fn of(start: &BytesStart) -> Node {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let attributes = start.attributes().with_checks(false).flatten().map(|a| (text(a.key.as_ref()), crate::html::decode_entities(&text(&a.value)))).collect();
        Node { name: text(start.name().as_ref()), attributes, ..Default::default() }
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// Like `attribute`, but with any prefix
    pub fn local_attribute(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(key, _)| local(key) == name).map(|(_, value)| value.as_str())
    }

    /// Children with this name, which has to fit with its prefix
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn first(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// The first child with this name after the prefix
    pub fn local_first(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| local(&c.name) == name)
    }

    /// Text of the first child with this name, without spaces around it. None if there is none.
    pub fn text_of(&self, name: &str) -> Option<String> {
        self.all(name).map(|c| c.text.trim()).find(|t| !t.is_empty()).map(str::to_string)
    }

    /// Calls `f` for this node and everything inside
    pub fn visit(&self, f: &mut impl FnMut(&Node)) {
        f(self);
        self.children.iter().for_each(|c| c.visit(f));
    }
}

/// No real file is nested that deep, and every level needs room on the stack
const DEEPEST: usize = 200;

/// The outermost node. Mistakes in the file are passed over as far as possible.
pub fn parse(xml: &str) -> Option<Node> {
    let mut reader = Reader::from_str(xml.trim_start_matches('\u{feff}').trim_start());
    let config = reader.config_mut();
    config.check_end_names = false;
    config.allow_unmatched_ends = true;
    config.allow_dangling_amp = true;
    let mut stack = vec![Node::default()];
    loop {
        match reader.read_event() {
            Ok(Event::Start(_)) if stack.len() > DEEPEST => {
                crate::debug!("[xml] The file is nested too deep");
                break;
            }
            Ok(Event::Start(start)) => stack.push(Node::of(&start)),
            Ok(Event::Empty(start)) => stack.last_mut()?.children.push(Node::of(&start)),
            Ok(Event::End(_)) if stack.len() > 1 => {
                let node = stack.pop()?;
                stack.last_mut()?.children.push(node);
            }
            Ok(Event::Text(text)) => {
                let text = String::from_utf8_lossy(&text).into_owned();
                stack.last_mut()?.text.push_str(&crate::html::decode_entities(&text));
            }
            Ok(Event::GeneralRef(name)) => {
                let text = format!("&{};", String::from_utf8_lossy(&name));
                stack.last_mut()?.text.push_str(&crate::html::decode_entities(&text));
            }
            Ok(Event::CData(text)) => {
                let text = String::from_utf8_lossy(&text).into_owned();
                stack.last_mut()?.text.push_str(&text);
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                crate::debug!("[xml] {error} at {}", reader.buffer_position());
                break;
            }
        }
    }
    while stack.len() > 1 {
        let node = stack.pop()?;
        stack.last_mut()?.children.push(node);
    }
    stack.pop()?.children.into_iter().next()
}

/// Text inside of XML
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Not allowed in XML at all
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t') => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested() {
        let root = parse(&"<a>".repeat(1_000_000)).unwrap();
        let mut count = 0;
        root.visit(&mut |_| count += 1);
        assert_eq!(count, DEEPEST);
    }

    #[test]
    fn tree() {
        let root = parse("<?xml version=\"1.0\"?><a:b x='1 &amp; 2'><c>One &lt;2&gt;</c><c><![CDATA[<p>]]></c><d/></a:b>").unwrap();
        assert_eq!((root.name.as_str(), root.attribute("x")), ("a:b", Some("1 & 2")));
        assert_eq!(root.all("c").map(|c| c.text.as_str()).collect::<Vec<_>>(), ["One <2>", "<p>"]);
        assert!(root.first("d").is_some());
        assert_eq!(parse("<a><b>Tom & Jerry</a>").unwrap().children[0].text, "Tom & Jerry");
    }
}
