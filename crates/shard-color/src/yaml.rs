//! The part of YAML that color configurations use: block maps and lists, flow lists and maps, tags, quoted and block
//! scalars, comments.

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    pub tag: String,
    pub v: Value,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    #[default]
    Null,
    Str(String),
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl Node {
    pub fn get(&self, key: &str) -> Option<&Node> {
        match &self.v {
            Value::Map(m) => m.iter().find(|e| e.0 == key).map(|e| &e.1),
            _ => None,
        }
    }

    pub fn str(&self) -> &str {
        match &self.v {
            Value::Str(s) => s,
            _ => "",
        }
    }

    pub fn text(&self, key: &str) -> &str {
        self.get(key).map_or("", |n| n.str())
    }

    pub fn items(&self) -> &[Node] {
        match &self.v {
            Value::Seq(s) => s,
            _ => &[],
        }
    }

    pub fn entries(&self) -> &[(String, Node)] {
        match &self.v {
            Value::Map(m) => m,
            _ => &[],
        }
    }

    /// The numbers of a list, or the one number a scalar holds.
    pub fn numbers(&self) -> Vec<f64> {
        match &self.v {
            Value::Str(s) => s.parse().ok().into_iter().collect(),
            Value::Seq(s) => s.iter().filter_map(|n| n.str().parse().ok()).collect(),
            _ => Vec::new(),
        }
    }

    pub fn strings(&self) -> Vec<String> {
        match &self.v {
            Value::Str(s) if !s.is_empty() => vec![s.clone()],
            Value::Seq(s) => s.iter().map(|n| n.str().to_string()).collect(),
            _ => Vec::new(),
        }
    }
}

struct Lines {
    v: Vec<(usize, String)>,
    i: usize,
}

pub fn parse(text: &str) -> Result<Node, String> {
    let v = text
        .lines()
        .map(|l| {
            let t = l.trim_end();
            (t.len() - t.trim_start_matches(' ').len(), t.trim_start_matches(' ').to_string())
        })
        .collect();
    let mut l = Lines { v, i: 0 };
    l.skip_blank();
    let at = l.v.get(l.i).map_or(0, |x| x.0);
    l.block(at)
}

/// Text up to a comment (a `#` at the start or after a space, outside quotes).
fn uncommented(s: &str) -> &str {
    let (mut quote, mut before) = (None, ' ');
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if (c == '"' || c == '\'') && matches!(before, ' ' | '[' | '{' | ',') => quote = Some(c),
            None if c == '#' && before == ' ' => return s[..i].trim_end(),
            None => {}
        }
        before = c;
    }
    s.trim_end()
}

/// Where the `:` that ends the key of `s` is.
fn key_end(s: &str) -> Option<usize> {
    if let Some(q) = s.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let end = s[1..].find(q)? + 2;
        return s[end..].starts_with(':').then_some(end);
    }
    if s.starts_with(['[', '{', '!', '|', '>']) {
        return None;
    }
    s.char_indices().find(|(i, c)| *c == ':' && (s.len() == i + 1 || s[i + 1..].starts_with(' '))).map(|(i, _)| i)
}

fn unquoted(s: &str) -> String {
    let s = s.trim();
    match s.chars().next() {
        Some('"') if s.len() >= 2 && s.ends_with('"') => s[1..s.len() - 1].replace("\\n", "\n").replace("\\t", "\t").replace("\\\"", "\"").replace("\\\\", "\\"),
        Some('\'') if s.len() >= 2 && s.ends_with('\'') => s[1..s.len() - 1].replace("''", "'"),
        _ => s.to_string(),
    }
}

/// Split a leading tag off.
fn tagged(s: &str) -> (String, &str) {
    let Some(rest) = s.strip_prefix('!') else { return (String::new(), s) };
    if let Some((tag, after)) = rest.strip_prefix('<').and_then(|r| r.split_once('>')) {
        return (tag.to_string(), after.trim_start());
    }
    let (tag, after) = rest.split_once(' ').unwrap_or((rest, ""));
    (tag.to_string(), after.trim_start())
}

impl Lines {
    fn skip_blank(&mut self) {
        while self.v.get(self.i).is_some_and(|l| l.1.is_empty() || l.1.starts_with('#') || l.1 == "---") {
            self.i += 1;
        }
    }

    fn block(&mut self, indent: usize) -> Result<Node, String> {
        self.skip_blank();
        let Some((at, line)) = self.v.get(self.i).cloned() else { return Ok(Node::default()) };
        if at < indent {
            return Ok(Node::default());
        }
        if line == "-" || line.starts_with("- ") {
            return self.seq(at);
        }
        if key_end(&line).is_some() {
            return self.map(at);
        }
        self.i += 1;
        self.value(&line, at.max(1) - 1)
    }

    fn seq(&mut self, at: usize) -> Result<Node, String> {
        let mut out = Vec::new();
        loop {
            self.skip_blank();
            let Some((i, line)) = self.v.get(self.i).cloned() else { break };
            if i != at || !(line == "-" || line.starts_with("- ")) {
                break;
            }
            let rest = line[1..].trim_start().to_string();
            if key_end(&rest).is_some() {
                let inner = at + (line.len() - rest.len());
                self.v[self.i] = (inner, rest);
                out.push(self.map(inner)?);
            } else {
                self.i += 1;
                out.push(self.value(&rest, at)?);
            }
        }
        Ok(Node { tag: String::new(), v: Value::Seq(out) })
    }

    fn map(&mut self, at: usize) -> Result<Node, String> {
        let mut out = Vec::new();
        loop {
            self.skip_blank();
            let Some((i, line)) = self.v.get(self.i).cloned() else { break };
            if i != at {
                if i > at {
                    return Err(format!("line {}: unexpected indentation", self.i + 1));
                }
                break;
            }
            let Some(k) = key_end(&line) else { break };
            self.i += 1;
            out.push((unquoted(&line[..k]), self.value(line[k + 1..].trim_start(), at)?));
        }
        Ok(Node { tag: String::new(), v: Value::Map(out) })
    }

    /// The value written after a key or a dash at column `parent`.
    fn value(&mut self, text: &str, parent: usize) -> Result<Node, String> {
        let (tag, rest) = tagged(text);
        let rest = if rest.starts_with('#') { "" } else { rest };
        if rest.is_empty() {
            self.skip_blank();
            let mut n = match self.v.get(self.i) {
                Some((i, l)) if *i > parent || (*i == parent && l.starts_with("- ")) => {
                    let i = *i;
                    self.block(i)?
                }
                _ => Node::default(),
            };
            if !tag.is_empty() {
                n.tag = tag;
            }
            return Ok(n);
        }
        if rest.starts_with(['|', '>']) {
            let mut out = String::new();
            let mut indent = None;
            while let Some((i, l)) = self.v.get(self.i) {
                if !l.is_empty() {
                    if *i <= parent {
                        break;
                    }
                    let base = *indent.get_or_insert(*i);
                    out.push_str(&" ".repeat(i.saturating_sub(base)));
                    out.push_str(l);
                }
                out.push('\n');
                self.i += 1;
            }
            return Ok(Node { tag, v: Value::Str(out.trim_end().to_string()) });
        }
        if rest.starts_with(['[', '{']) {
            let mut all = uncommented(rest).to_string();
            while !balanced(&all) {
                let Some((_, l)) = self.v.get(self.i) else { return Err("a list is not closed".into()) };
                all.push(' ');
                all.push_str(uncommented(l));
                self.i += 1;
            }
            let mut f = Flow { s: all.chars().collect(), i: 0 };
            let mut n = f.node()?;
            if !tag.is_empty() {
                n.tag = tag;
            }
            return Ok(n);
        }
        Ok(Node { tag, v: Value::Str(unquoted(uncommented(rest))) })
    }
}

fn balanced(s: &str) -> bool {
    let (mut depth, mut quote, mut before) = (0i32, None, ' ');
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if (c == '"' || c == '\'') && matches!(before, ' ' | '[' | '{' | ',') => quote = Some(c),
            None if c == '[' || c == '{' => depth += 1,
            None if c == ']' || c == '}' => depth -= 1,
            None => {}
        }
        before = c;
    }
    depth <= 0
}

struct Flow {
    s: Vec<char>,
    i: usize,
}

impl Flow {
    fn space(&mut self) {
        while self.s.get(self.i).is_some_and(|c| c.is_whitespace()) {
            self.i += 1;
        }
    }

    fn node(&mut self) -> Result<Node, String> {
        self.space();
        let mut tag = String::new();
        if self.s.get(self.i) == Some(&'!') {
            let rest: String = self.s[self.i..].iter().collect();
            let (t, after) = tagged(&rest);
            tag = t;
            self.i = self.s.len() - after.chars().count();
        }
        let v = match self.s.get(self.i) {
            Some('[') => {
                self.i += 1;
                let mut out = Vec::new();
                loop {
                    self.space();
                    match self.s.get(self.i) {
                        Some(']') => break self.i += 1,
                        Some(',') => self.i += 1,
                        Some(_) => out.push(self.node()?),
                        None => return Err("a list is not closed".into()),
                    }
                }
                Value::Seq(out)
            }
            Some('{') => {
                self.i += 1;
                let mut out = Vec::new();
                loop {
                    self.space();
                    match self.s.get(self.i) {
                        Some('}') => break self.i += 1,
                        Some(',') => self.i += 1,
                        Some(_) => {
                            let key = self.scalar(true);
                            self.space();
                            let v = if self.s.get(self.i) == Some(&':') {
                                self.i += 1;
                                self.node()?
                            } else {
                                Node::default()
                            };
                            out.push((key, v));
                        }
                        None => return Err("a map is not closed".into()),
                    }
                }
                Value::Map(out)
            }
            _ => Value::Str(self.scalar(false)),
        };
        Ok(Node { tag, v })
    }

    fn scalar(&mut self, key: bool) -> String {
        self.space();
        let start = self.i;
        if let Some(q) = self.s.get(self.i).copied().filter(|c| *c == '"' || *c == '\'') {
            self.i += 1;
            while self.s.get(self.i).is_some_and(|c| *c != q) {
                self.i += 1;
            }
            self.i = (self.i + 1).min(self.s.len());
        } else {
            while let Some(c) = self.s.get(self.i) {
                let ends_key = *c == ':' && self.s.get(self.i + 1).is_none_or(|n| n.is_whitespace());
                if matches!(c, ',' | ']' | '}') || (key && ends_key) {
                    break;
                }
                self.i += 1;
            }
        }
        unquoted(&self.s[start..self.i].iter().collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_a_configuration_writes() {
        let n = parse(
            "version: 2.1  # a comment\n\nroles:\n  scene_linear: ACES - ACEScg\n  data: Raw\ndisplays:\n  sRGB - Display:\n    - !<View> {name: Rec.709 (D60 sim.), colorspace: \"Out, put\"}\n    - !<Views> [Raw, Log]\nspaces:\n  - !<ColorSpace>\n    name: A\n    aliases: [a, \"b c\"]\n    description: |\n      two\n        lines\n\n      here\n    to_reference: !<GroupTransform>\n      children:\n        - !<MatrixTransform> {matrix: [1, 0,\n            -2.5e-3]}\n        - !<FileTransform> {src: x.spi1d}\n  - !<ColorSpace>\n    name: B\n",
        )
        .unwrap();
        assert_eq!(n.text("version"), "2.1");
        assert_eq!(n.get("roles").unwrap().text("scene_linear"), "ACES - ACEScg");
        let views = n.get("displays").unwrap().get("sRGB - Display").unwrap().items();
        assert_eq!((views[0].tag.as_str(), views[0].text("name"), views[0].text("colorspace")), ("View", "Rec.709 (D60 sim.)", "Out, put"));
        assert_eq!(views[1].strings(), ["Raw", "Log"]);
        let s = n.get("spaces").unwrap().items();
        assert_eq!((s.len(), s[1].text("name")), (2, "B"));
        assert_eq!(s[0].get("aliases").unwrap().strings(), ["a", "b c"]);
        assert_eq!(s[0].text("description"), "two\n  lines\n\nhere");
        let t = s[0].get("to_reference").unwrap();
        assert_eq!(t.tag, "GroupTransform");
        assert_eq!(t.get("children").unwrap().items()[0].get("matrix").unwrap().numbers(), [1.0, 0.0, -2.5e-3]);
    }
}
