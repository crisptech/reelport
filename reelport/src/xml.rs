//! A small XML reader of reelport's own, for DASH manifests (MPDs): elements, attributes and text. No DTD (a
//! DOCTYPE is refused), no entities but the five predefined ones and character references (anything else is
//! refused), no external anything; comments and processing instructions are skipped, CDATA is text. Depth, element
//! count, attribute count and text sizes are limited, so a hostile document is refused fast and in bounded memory.
//! Names keep their prefixes ("xlink:href"); `Element::name` is the local name.

pub type Result<T> = std::result::Result<T, String>;

/// The deepest nesting read (an MPD is 7 levels deep at most: MPD, Period, AdaptationSet, Representation,
/// SegmentTemplate, SegmentTimeline, S).
pub const MAX_DEPTH: usize = 32;
/// The most elements a document may hold (an SegmentList of a long programme has one per segment).
pub const MAX_ELEMENTS: usize = 1_000_000;
/// The most attributes on one element.
pub const MAX_ATTRS: usize = 64;
/// The longest attribute value or text of one element (a ContentProtection's pssh is a few KB).
pub const MAX_VALUE: usize = 1 << 20;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Element {
    /// The name as written ("cenc:pssh").
    pub qname: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Element>,
    /// The element's own text (its children's not included), entities resolved, not trimmed.
    pub text: String,
}

impl Element {
    /// The local name (without its prefix).
    pub fn name(&self) -> &str {
        self.qname.rsplit(':').next().unwrap_or("")
    }

    /// An attribute by its name as written ("width", "xlink:href").
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The children with local name `name`.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.name() == name)
    }

    pub fn first(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.name() == name)
    }

    /// The attribute with a prefix whose local part is `local` ("xlink:href" for "href" with any prefix).
    pub fn attr_local(&self, local: &str) -> Option<(&str, &str)> {
        self.attrs.iter().find(|(n, _)| n.rsplit(':').next() == Some(local) && n.contains(':')).map(|(n, v)| (n.as_str(), v.as_str()))
    }
}

fn is_name_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b':' || c >= 0x80
}

fn is_name(c: u8) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == b'-' || c == b'.'
}

struct Reader<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    elements: usize,
}

impl<'a> Reader<'a> {
    fn err<T>(&self, what: &str) -> Result<T> {
        Err(format!("the DASH manifest is not well-formed XML: {what} (at octet {})", self.i))
    }

    fn starts(&self, p: &str) -> bool {
        self.b[self.i..].starts_with(p.as_bytes())
    }

    fn skip_space(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    /// Up to and past `end`; what came before it.
    fn until(&mut self, end: &str, what: &str) -> Result<&'a str> {
        match self.s[self.i..].find(end) {
            Some(k) => {
                let out = &self.s[self.i..self.i + k];
                self.i += k + end.len();
                Ok(out)
            }
            None => self.err(&format!("{what} that never ends")),
        }
    }

    fn name(&mut self) -> Result<&'a str> {
        let start = self.i;
        if self.i >= self.b.len() || !is_name_start(self.b[self.i]) {
            return self.err("a name expected");
        }
        while self.i < self.b.len() && is_name(self.b[self.i]) {
            self.i += 1;
        }
        // names stop on ASCII; a multi-octet character is wholly inside (its octets are all >= 0x80)
        Ok(&self.s[start..self.i])
    }

    /// Skips what may come between elements: space, comments, processing instructions. Refuses a DOCTYPE.
    fn misc(&mut self) -> Result<()> {
        loop {
            self.skip_space();
            if self.starts("<!--") {
                self.i += 4;
                self.until("-->", "a comment")?;
            } else if self.starts("<?") {
                self.i += 2;
                self.until("?>", "a processing instruction")?;
            } else if self.starts("<!DOCTYPE") || self.starts("<!doctype") {
                return Err("the DASH manifest has a DOCTYPE (document type definitions and their entities are not read)".into());
            } else {
                return Ok(());
            }
        }
    }
}

/// Text with its references resolved: the five predefined entities and &#N; / &#xN;; anything else is refused.
fn unescape(raw: &str, out: &mut String) -> Result<()> {
    let mut rest = raw;
    while let Some(k) = rest.find('&') {
        out.push_str(&rest[..k]);
        let after = &rest[k + 1..];
        let end = after.find(';').filter(|&e| e <= 12).ok_or("the DASH manifest has an '&' that starts no reference")?;
        let name = &after[..end];
        let c = match name {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(h) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                    u32::from_str_radix(h, 16).ok()
                } else if let Some(d) = name.strip_prefix('#') {
                    d.parse::<u32>().ok()
                } else {
                    return Err(format!("the DASH manifest uses the entity &{name}; (only XML's five and character references are read)"));
                };
                code.and_then(char::from_u32).filter(|&c| c != '\0').ok_or_else(|| format!("the DASH manifest has a bad character reference &{name};"))?
            }
        };
        out.push(c);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    if out.len() > MAX_VALUE {
        return Err(format!("the DASH manifest has a text or attribute of more than {MAX_VALUE} octets"));
    }
    Ok(())
}

/// Reads a whole document: its root element.
pub fn parse(text: &str) -> Result<Element> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut r = Reader { s: text, b: text.as_bytes(), i: 0, elements: 0 };
    r.misc()?;
    if !r.starts("<") {
        return r.err("no root element");
    }
    // the open elements (the root at the bottom)
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    loop {
        if stack.is_empty() {
            if root.is_some() {
                r.misc()?;
                if r.i < r.b.len() {
                    return r.err("something after the root element");
                }
                return Ok(root.unwrap_or_default());
            }
        } else {
            // text up to the next markup
            let start = r.i;
            let k = r.s[r.i..].find('<').map_or(r.b.len(), |k| r.i + k);
            if k == r.b.len() {
                return r.err("the document ends inside an element");
            }
            if k - start > MAX_VALUE {
                return Err(format!("the DASH manifest has a text of more than {MAX_VALUE} octets"));
            }
            if k > start {
                let top = stack.last_mut().ok_or("no open element")?;
                unescape(&r.s[start..k], &mut top.text)?;
            }
            r.i = k;
        }
        // markup
        if r.starts("<!--") {
            r.i += 4;
            r.until("-->", "a comment")?;
            continue;
        }
        if r.starts("<?") {
            r.i += 2;
            r.until("?>", "a processing instruction")?;
            continue;
        }
        if r.starts("<![CDATA[") {
            r.i += 9;
            let t = r.until("]]>", "a CDATA section")?;
            let top = stack.last_mut().ok_or("CDATA outside the root element")?;
            top.text.push_str(t);
            if top.text.len() > MAX_VALUE {
                return Err(format!("the DASH manifest has a text of more than {MAX_VALUE} octets"));
            }
            continue;
        }
        if r.starts("<!") {
            if r.starts("<!DOCTYPE") || r.starts("<!doctype") {
                return Err("the DASH manifest has a DOCTYPE (document type definitions and their entities are not read)".into());
            }
            return r.err("a markup declaration");
        }
        if r.starts("</") {
            r.i += 2;
            let name = r.name()?;
            r.skip_space();
            if !r.starts(">") {
                return r.err("an end tag that doesn't close");
            }
            r.i += 1;
            let done = stack.pop().ok_or("an end tag with no element open")?;
            if done.qname != name {
                return Err(format!("the DASH manifest is not well-formed XML: </{name}> closes <{}>", done.qname));
            }
            match stack.last_mut() {
                Some(parent) => parent.children.push(done),
                None => root = Some(done),
            }
            continue;
        }
        // a start tag
        r.i += 1;
        let qname = r.name()?.to_string();
        r.elements += 1;
        if r.elements > MAX_ELEMENTS {
            return Err(format!("the DASH manifest has more than {MAX_ELEMENTS} elements"));
        }
        if stack.len() >= MAX_DEPTH {
            return Err(format!("the DASH manifest nests elements more than {MAX_DEPTH} deep"));
        }
        let mut el = Element { qname, ..Default::default() };
        let empty = loop {
            let before = r.i;
            r.skip_space();
            if r.starts("/>") {
                r.i += 2;
                break true;
            }
            if r.starts(">") {
                r.i += 1;
                break false;
            }
            if r.i == before {
                return r.err("attributes not apart");
            }
            let an = r.name()?.to_string();
            r.skip_space();
            if !r.starts("=") {
                return r.err("an attribute without a value");
            }
            r.i += 1;
            r.skip_space();
            let q = match r.b.get(r.i) {
                Some(b'"') => "\"",
                Some(b'\'') => "'",
                _ => return r.err("an attribute value not in quotes"),
            };
            r.i += 1;
            let raw = r.until(q, "an attribute value")?;
            if raw.contains('<') {
                return r.err("'<' in an attribute value");
            }
            if raw.len() > MAX_VALUE {
                return Err(format!("the DASH manifest has an attribute of more than {MAX_VALUE} octets"));
            }
            let mut v = String::new();
            unescape(raw, &mut v)?;
            if el.attrs.iter().any(|(n, _)| *n == an) {
                return Err(format!("the DASH manifest is not well-formed XML: attribute {an} twice"));
            }
            if el.attrs.len() >= MAX_ATTRS {
                return Err(format!("the DASH manifest has an element with more than {MAX_ATTRS} attributes"));
            }
            el.attrs.push((an, v));
        };
        if empty {
            match stack.last_mut() {
                Some(parent) => parent.children.push(el),
                None => root = Some(el),
            }
        } else {
            stack.push(el);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elements_attributes_text_and_references() {
        let doc = "\u{feff}<?xml version=\"1.0\"?>\n<!-- a comment -->\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" type='static'>\n <BaseURL>a&amp;b&#47;&#x41;</BaseURL>\n <Period xlink:href=\"x.xml\"/><![CDATA[<raw>]]><?pi ?></MPD>";
        let e = parse(doc).unwrap();
        assert_eq!(e.name(), "MPD");
        assert_eq!(e.attr("type"), Some("static"));
        assert_eq!(e.first("BaseURL").unwrap().text, "a&b/A");
        assert_eq!(e.first("Period").unwrap().attr_local("href"), Some(("xlink:href", "x.xml")));
        assert!(e.text.contains("<raw>"));
        assert_eq!(e.all("Period").count(), 1);
    }

    #[test]
    fn dtds_unknown_entities_and_bad_structure_are_refused() {
        for (doc, why) in [
            ("<!DOCTYPE MPD [<!ENTITY a \"aaaa\">]><MPD>&a;</MPD>", "DOCTYPE"),
            ("<MPD>&a;</MPD>", "entity"),
            ("<MPD a=\"&#0;\"/>", "character reference"),
            ("<MPD><A></B></MPD>", "closes"),
            ("<MPD a='1' a='2'/>", "twice"),
            ("<MPD>", "ends inside"),
            ("<MPD/><MPD/>", "after the root"),
            ("<MPD a=1/>", "quotes"),
            ("", "no root"),
            ("<MPD><!-- </MPD>", "never ends"),
        ] {
            let e = parse(doc).unwrap_err();
            assert!(e.contains(why), "{doc}: {e}");
        }
    }

    /// XML bombs: deep nesting, a huge attribute, many attributes, entity tricks, many elements: each refused, fast.
    #[test]
    fn xml_bombs_are_refused_fast() {
        let t0 = std::time::Instant::now();
        let deep = "<a>".repeat(100_000) + &"</a>".repeat(100_000);
        assert!(parse(&deep).unwrap_err().contains("deep"));
        let huge = format!("<MPD a=\"{}\"/>", "x".repeat(MAX_VALUE + 10));
        assert!(parse(&huge).unwrap_err().contains("octets"));
        let many: String = (0..100).map(|i| format!(" a{i}='1'")).collect();
        assert!(parse(&format!("<MPD{many}/>")).unwrap_err().contains("attributes"));
        let lol = "<!DOCTYPE lolz [<!ENTITY lol \"lol\"><!ENTITY lol2 \"&lol;&lol;&lol;&lol;&lol;\">]><lolz>&lol2;</lolz>";
        assert!(parse(lol).unwrap_err().contains("DOCTYPE"));
        assert!(parse("<MPD>&lol2;</MPD>").unwrap_err().contains("entity"));
        let ext = "<MPD><x>&xxe;</x></MPD>";
        assert!(parse(ext).unwrap_err().contains("entity"));
        let lots = format!("<MPD>{}</MPD>", "<S/>".repeat(MAX_ELEMENTS + 1));
        assert!(parse(&lots).unwrap_err().contains("elements"));
        let refs = format!("<MPD>{}</MPD>", "&amp;".repeat(MAX_VALUE / 2 + 1));
        assert!(parse(&refs).unwrap_err().contains("octets"));
        // the control: the same shapes within the limits are read
        assert!(parse(&("<a>".repeat(MAX_DEPTH) + &"</a>".repeat(MAX_DEPTH))).is_ok());
        assert!(parse(&format!("<MPD>{}</MPD>", "<S/>".repeat(1000))).is_ok());
        let took = t0.elapsed();
        println!("xml bombs refused in {took:?}");
        assert!(took < std::time::Duration::from_secs(3), "{took:?}");
    }
}
