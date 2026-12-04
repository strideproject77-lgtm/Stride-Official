//! A small backtracking regular-expression engine implementing the commonly used
//! subset of `java.util.regex`: literals, `.`, classes (`[a-z]`, negation, `\d\w\s`
//! and their negations), anchors (`^ $ \b \B`), capturing / non-capturing groups,
//! alternation, greedy / lazy / possessive-free quantifiers (`* + ? {m,n}`),
//! back-references (`\1`) and the `(?i)` flag. Indices are `char` positions.
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class { ranges: Vec<(char, char)>, negated: bool },
    Start,
    End,
    WordBoundary(bool),
    Group(Box<Node>, Option<usize>),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat { node: Box<Node>, min: usize, max: usize, greedy: bool },
    BackRef(usize),
}

#[derive(Debug)]
pub struct Regex {
    root: Node,
    groups: usize,
    case_insensitive: bool,
    dot_all: bool,
    multiline: bool,
}

pub type Captures = Vec<Option<(usize, usize)>>;

const CASE_INSENSITIVE: i32 = 2;
const MULTILINE: i32 = 8;
const DOT_ALL: i32 = 32;

struct Parser { chars: Vec<char>, pos: usize, groups: usize, ci: bool, dot_all: bool, multiline: bool }

impl Parser {
    fn peek(&self) -> Option<char> { self.chars.get(self.pos).copied() }
    fn eat(&mut self, c: char) -> bool { if self.peek() == Some(c) { self.pos += 1; true } else { false } }

    fn alternation(&mut self) -> Result<Node, String> {
        let mut branches = vec![self.concat()?];
        while self.eat('|') { branches.push(self.concat()?); }
        Ok(if branches.len() == 1 { branches.remove(0) } else { Node::Alt(branches) })
    }

    fn concat(&mut self) -> Result<Node, String> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' { break; }
            let atom = self.atom()?;
            items.push(self.quantified(atom)?);
        }
        Ok(Node::Concat(items))
    }

    fn quantified(&mut self, atom: Node) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => { self.pos += 1; (0, usize::MAX) }
            Some('+') => { self.pos += 1; (1, usize::MAX) }
            Some('?') => { self.pos += 1; (0, 1) }
            Some('{') => {
                let close = self.chars[self.pos..].iter().position(|c| *c == '}')
                    .ok_or("Unclosed counted closure")? + self.pos;
                let body: String = self.chars[self.pos + 1..close].iter().collect();
                let parse = |text: &str| text.trim().parse::<usize>().map_err(|_| format!("Illegal repetition {{{body}}}"));
                let (min, max) = match body.split_once(',') {
                    None => { let n = parse(&body)?; (n, n) }
                    Some((low, "")) => (parse(low)?, usize::MAX),
                    Some((low, high)) => (parse(low)?, parse(high)?),
                };
                if min > max { return Err(format!("Illegal repetition range {{{body}}}")); }
                self.pos = close + 1;
                (min, max)
            }
            _ => return Ok(atom),
        };
        let greedy = !self.eat('?');
        self.eat('+'); // possessive quantifier: accepted, treated as greedy
        Ok(Node::Repeat { node: Box::new(atom), min, max, greedy })
    }

    fn atom(&mut self) -> Result<Node, String> {
        let c = self.peek().ok_or("Unexpected end of pattern")?;
        self.pos += 1;
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '(' => {
                let mut capture = None;
                if self.eat('?') {
                    if self.eat(':') {
                    } else if self.peek() == Some('i') {
                        // Inline flags: (?i) switches the whole pattern to case-insensitive.
                        while let Some(flag) = self.peek() {
                            self.pos += 1;
                            match flag { 'i' => self.ci = true, 's' => self.dot_all = true, 'm' => self.multiline = true, ')' => break, _ => {} }
                        }
                        return Ok(Node::Concat(Vec::new()));
                    } else {
                        return Err("Unsupported group construct".into());
                    }
                } else {
                    self.groups += 1;
                    capture = Some(self.groups);
                }
                let inner = self.alternation()?;
                if !self.eat(')') { return Err("Unclosed group".into()); }
                Node::Group(Box::new(inner), capture)
            }
            '[' => self.class()?,
            '\\' => self.escape(false)?,
            ')' => return Err("Unmatched closing ')'".into()),
            '*' | '+' | '?' => return Err(format!("Dangling meta character '{c}'")),
            other => Node::Char(other),
        })
    }

    fn escape_class(c: char) -> Option<(Vec<(char, char)>, bool)> {
        let digits = vec![('0', '9')];
        let word = vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')];
        let space = vec![(' ', ' '), ('\t', '\r')];
        Some(match c {
            'd' => (digits, false), 'D' => (digits, true),
            'w' => (word, false), 'W' => (word, true),
            's' => (space, false), 'S' => (space, true),
            _ => return None,
        })
    }

    fn escape(&mut self, in_class: bool) -> Result<Node, String> {
        let c = self.peek().ok_or("Unexpected end after backslash")?;
        self.pos += 1;
        if let Some((ranges, negated)) = Self::escape_class(c) { return Ok(Node::Class { ranges, negated }); }
        Ok(match c {
            'b' if !in_class => Node::WordBoundary(true),
            'B' if !in_class => Node::WordBoundary(false),
            'n' => Node::Char('\n'), 't' => Node::Char('\t'), 'r' => Node::Char('\r'), 'f' => Node::Char('\x0c'),
            '1'..='9' if !in_class => Node::BackRef(c as usize - '0' as usize),
            'Q' => {
                let mut literal = Vec::new();
                while self.pos < self.chars.len() {
                    if self.chars[self.pos] == '\\' && self.chars.get(self.pos + 1) == Some(&'E') { self.pos += 2; break; }
                    literal.push(Node::Char(self.chars[self.pos]));
                    self.pos += 1;
                }
                Node::Concat(literal)
            }
            c if c.is_ascii_alphabetic() => return Err(format!("Illegal/unsupported escape sequence \\{c}")),
            other => Node::Char(other),
        })
    }

    fn class(&mut self) -> Result<Node, String> {
        let negated = self.eat('^');
        let mut ranges = Vec::new();
        let mut first = true;
        loop {
            let c = self.peek().ok_or("Unclosed character class")?;
            self.pos += 1;
            if c == ']' && !first { break; }
            first = false;
            let low = if c == '\\' {
                match self.escape(true)? {
                    Node::Char(ch) => ch,
                    Node::Class { ranges: inner, negated: false } => { ranges.extend(inner); continue; }
                    Node::Class { ranges: inner, negated: true } => {
                        // Complement of a predefined class inside a class: expand over the BMP gaps.
                        let mut sorted = inner; sorted.sort();
                        let mut next = 0u32;
                        for (lo, hi) in sorted {
                            if (lo as u32) > next { if let (Some(a), Some(b)) = (char::from_u32(next), char::from_u32(lo as u32 - 1)) { ranges.push((a, b)); } }
                            next = hi as u32 + 1;
                        }
                        if let Some(a) = char::from_u32(next) { ranges.push((a, '\u{FFFF}')); }
                        continue;
                    }
                    _ => return Err("Unsupported escape in character class".into()),
                }
            } else { c };
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|n| *n != ']') {
                self.pos += 1;
                let mut high = self.peek().ok_or("Unclosed character class")?;
                self.pos += 1;
                if high == '\\' { if let Node::Char(ch) = self.escape(true)? { high = ch; } }
                if high < low { return Err("Illegal character range".into()); }
                ranges.push((low, high));
            } else { ranges.push((low, low)); }
        }
        Ok(Node::Class { ranges, negated })
    }
}

impl Regex {
    pub fn new(pattern: &str, flags: i32) -> Result<Regex, String> {
        let mut parser = Parser {
            chars: pattern.chars().collect(), pos: 0, groups: 0,
            ci: flags & CASE_INSENSITIVE != 0, dot_all: flags & DOT_ALL != 0, multiline: flags & MULTILINE != 0,
        };
        let root = parser.alternation()?;
        if parser.pos != parser.chars.len() { return Err("Unmatched closing ')'".into()); }
        Ok(Regex { root, groups: parser.groups, case_insensitive: parser.ci, dot_all: parser.dot_all, multiline: parser.multiline })
    }

    pub fn group_count(&self) -> usize { self.groups }

    /// Anchored match starting exactly at `start`.
    pub fn match_at(&self, text: &[char], start: usize, must_end_at_end: bool) -> Option<Captures> {
        let mut caps: Captures = vec![None; self.groups + 1];
        let mut end = None;
        let finished = self.run(&self.root, text, start, &mut caps, &mut |position, _| {
            if must_end_at_end && position != text.len() { return false; }
            end = Some(position);
            true
        });
        finished.then(|| { caps[0] = Some((start, end.unwrap_or(start))); caps })
    }

    /// First match at or after `from`.
    pub fn find_from(&self, text: &[char], from: usize) -> Option<Captures> {
        (from..=text.len()).find_map(|start| self.match_at(text, start, false))
    }

    fn eq(&self, a: char, b: char) -> bool {
        a == b || (self.case_insensitive && a.to_lowercase().eq(b.to_lowercase()))
    }

    fn is_word(c: char) -> bool { c.is_alphanumeric() || c == '_' }

    fn run(&self, node: &Node, text: &[char], pos: usize, caps: &mut Captures, k: &mut dyn FnMut(usize, &mut Captures) -> bool) -> bool {
        match node {
            Node::Char(c) => text.get(pos).is_some_and(|t| self.eq(*t, *c)) && k(pos + 1, caps),
            Node::Any => text.get(pos).is_some_and(|t| self.dot_all || !matches!(t, '\n' | '\r')) && k(pos + 1, caps),
            Node::Class { ranges, negated } => {
                let Some(&t) = text.get(pos) else { return false };
                let inside = ranges.iter().any(|(lo, hi)| (*lo <= t && t <= *hi)
                    || (self.case_insensitive && t.to_lowercase().chain(t.to_uppercase()).any(|v| *lo <= v && v <= *hi)));
                inside != *negated && k(pos + 1, caps)
            }
            Node::Start => (pos == 0 || (self.multiline && text[pos - 1] == '\n')) && k(pos, caps),
            Node::End => (pos == text.len() || (self.multiline && text[pos] == '\n')
                || (pos + 1 == text.len() && text[pos] == '\n')) && k(pos, caps),
            Node::WordBoundary(expected) => {
                let before = pos > 0 && Self::is_word(text[pos - 1]);
                let after = pos < text.len() && Self::is_word(text[pos]);
                ((before != after) == *expected) && k(pos, caps)
            }
            Node::BackRef(n) => match caps.get(*n).copied().flatten() {
                Some((s, e)) => {
                    let len = e - s;
                    pos + len <= text.len() && (0..len).all(|i| self.eq(text[s + i], text[pos + i])) && k(pos + len, caps)
                }
                None => false,
            },
            Node::Group(inner, capture) => {
                let capture = *capture;
                self.run(inner, text, pos, caps, &mut |end, caps| {
                    let saved = capture.map(|i| caps[i]);
                    if let Some(i) = capture { caps[i] = Some((pos, end)); }
                    if k(end, caps) { return true; }
                    if let (Some(i), Some(old)) = (capture, saved) { caps[i] = old; }
                    false
                })
            }
            Node::Concat(items) => self.run_sequence(items, text, pos, caps, k),
            Node::Alt(branches) => branches.iter().any(|branch| self.run(branch, text, pos, caps, k)),
            Node::Repeat { node, min, max, greedy } => self.run_repeat(node, *min, *max, *greedy, 0, text, pos, caps, k),
        }
    }

    fn run_sequence(&self, items: &[Node], text: &[char], pos: usize, caps: &mut Captures, k: &mut dyn FnMut(usize, &mut Captures) -> bool) -> bool {
        match items.split_first() {
            None => k(pos, caps),
            Some((first, rest)) => self.run(first, text, pos, caps, &mut |next, caps| self.run_sequence(rest, text, next, caps, k)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_repeat(&self, node: &Node, min: usize, max: usize, greedy: bool, count: usize, text: &[char], pos: usize,
                  caps: &mut Captures, k: &mut dyn FnMut(usize, &mut Captures) -> bool) -> bool {
        let mut more = |caps: &mut Captures, k: &mut dyn FnMut(usize, &mut Captures) -> bool| -> bool {
            count < max && self.run(node, text, pos, caps, &mut |next, caps| {
                // An empty iteration can never make progress; stop to avoid looping forever.
                if next == pos && count >= min { return false; }
                self.run_repeat(node, min, max, greedy, count + 1, text, next, caps, k)
            })
        };
        if count < min { return more(caps, k); }
        if greedy { more(caps, k) || k(pos, caps) } else { k(pos, caps) || more(caps, k) }
    }
}

/// `String.split(regex, limit)` semantics: a leading empty string is dropped only for
/// a zero-width match at 0, and with `limit == 0` trailing empty strings are removed.
pub fn split(regex: &Regex, input: &str, limit: i32) -> Vec<String> {
    let text: Vec<char> = input.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let (mut cursor, mut search) = (0usize, 0usize);
    while search <= text.len() {
        if limit > 0 && parts.len() as i32 == limit - 1 { break; }
        let Some(caps) = regex.find_from(&text, search) else { break };
        let (start, end) = caps[0].unwrap_or((search, search));
        if end == 0 { search = 1; continue; }              // zero-width match at the very start
        if start == end && start >= text.len() { break; }  // zero-width match at the end
        parts.push(text[cursor..start].iter().collect());
        cursor = end;
        search = if end == start { end + 1 } else { end };
    }
    parts.push(text[cursor.min(text.len())..].iter().collect());
    if limit == 0 { while parts.len() > 1 && parts.last().is_some_and(String::is_empty) { parts.pop(); } 
        if parts.len() == 1 && parts[0].is_empty() && !input.is_empty() { parts.clear(); } }
    parts
}

thread_local! {
    static CACHE: std::cell::RefCell<HashMap<(String, i32), Rc<Regex>>> = std::cell::RefCell::new(HashMap::new());
}

/// Compiles (with a small per-thread cache, since guests re-compile in loops).
pub fn compile(pattern: &str, flags: i32) -> Result<Rc<Regex>, String> {
    CACHE.with(|cache| {
        if let Some(found) = cache.borrow().get(&(pattern.to_owned(), flags)) { return Ok(found.clone()); }
        let regex = Rc::new(Regex::new(pattern, flags)
            .map_err(|message| format!("java.util.regex.PatternSyntaxException: {message} near index 0\n{pattern}"))?);
        let mut cache = cache.borrow_mut();
        if cache.len() > 256 { cache.clear(); }
        cache.insert((pattern.to_owned(), flags), regex.clone());
        Ok(regex)
    })
}

/// Expands `$1` / `${name-less}` / `\$` references of a Java replacement string.
pub fn expand_replacement(replacement: &str, text: &[char], caps: &Captures) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().ok_or("character to be escaped is missing")?),
            '$' => {
                let digit = chars.next().and_then(|d| d.to_digit(10)).ok_or("Illegal group reference")? as usize;
                match caps.get(digit) {
                    None => return Err(format!("java.lang.IndexOutOfBoundsException: No group {digit}")),
                    Some(Some((s, e))) => out.extend(&text[*s..*e]),
                    Some(None) => {}
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Replaces the first or every match; used by `String.replaceAll` and `Matcher.replaceAll`.
pub fn replace(regex: &Regex, input: &str, replacement: &str, all: bool) -> Result<String, String> {
    let text: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut cursor = 0;
    let mut search = 0;
    while search <= text.len() {
        let Some(caps) = regex.find_from(&text, search) else { break };
        let (start, end) = caps[0].unwrap_or((search, search));
        out.extend(&text[cursor..start]);
        out.push_str(&expand_replacement(replacement, &text, &caps)?);
        cursor = end;
        search = if end == start { end + 1 } else { end };
        if end == start && start < text.len() { out.push(text[start]); cursor = start + 1; }
        if !all { break; }
    }
    out.extend(&text[cursor.min(text.len())..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(pattern: &str, input: &str) -> Option<String> {
        let regex = Regex::new(pattern, 0).unwrap();
        let text: Vec<char> = input.chars().collect();
        regex.find_from(&text, 0).map(|caps| { let (s, e) = caps[0].unwrap(); text[s..e].iter().collect() })
    }

    fn full(pattern: &str, input: &str) -> bool {
        let text: Vec<char> = input.chars().collect();
        Regex::new(pattern, 0).unwrap().match_at(&text, 0, true).is_some()
    }

    #[test]
    fn classes_quantifiers_and_alternation() {
        assert_eq!(find(r"\d+", "abc 1234 x").as_deref(), Some("1234"));
        assert!(full(r"[a-z]+@[a-z]+\.(com|org)", "me@site.org"));
        assert!(!full(r"[a-z]+@[a-z]+\.(com|org)", "me@site.net"));
        assert_eq!(find(r"a{2,3}", "caaaat").as_deref(), Some("aaa"));
        assert_eq!(find(r"a+?", "aaa").as_deref(), Some("a"));
        assert!(full(r"[^0-9]*", "abc") && !full(r"[^0-9]*", "ab1"));
        assert!(full(r"\w+\s\S+", "hello world"));
    }

    #[test]
    fn anchors_boundaries_groups_and_backreferences() {
        assert_eq!(find(r"\bcat\b", "concat cat").as_deref(), Some("cat"));
        assert_eq!(find(r"^ab", "abab").as_deref(), Some("ab"));
        assert!(find(r"^b", "ab").is_none());
        assert!(full(r"(\w)\1", "aa") && !full(r"(\w)\1", "ab"));
        assert!(full(r"(?:ab)+", "ababab"));
        let regex = Regex::new(r"(\d+)-(\d+)", 0).unwrap();
        let text: Vec<char> = "tel 12-345".chars().collect();
        let caps = regex.find_from(&text, 0).unwrap();
        assert_eq!(caps[1], Some((4, 6)));
        assert_eq!(caps[2], Some((7, 10)));
        assert_eq!(regex.group_count(), 2);
    }

    #[test]
    fn case_insensitive_flag_and_inline_flag() {
        assert!(Regex::new("hello", 2).unwrap().find_from(&"HeLLo".chars().collect::<Vec<_>>(), 0).is_some());
        assert!(Regex::new("(?i)hello", 0).unwrap().find_from(&"HELLO".chars().collect::<Vec<_>>(), 0).is_some());
        assert!(find("hello", "HELLO").is_none());
    }

    #[test]
    fn replacement_expands_group_references_and_handles_empty_matches() {
        let regex = Regex::new(r"(\w+)@(\w+)", 0).unwrap();
        assert_eq!(replace(&regex, "a@b c@d", "$2:$1", true).unwrap(), "b:a d:c");
        assert_eq!(replace(&regex, "a@b c@d", "X", false).unwrap(), "X c@d");
        let empty = Regex::new("x*", 0).unwrap();
        assert_eq!(replace(&empty, "abc", "-", true).unwrap(), "-a-b-c-");
        assert!(replace(&regex, "a@b", "$9", true).is_err());
    }

    #[test]
    fn split_follows_java_rules() {
        let split = |pattern: &str, input: &str, limit: i32| super::split(&Regex::new(pattern, 0).unwrap(), input, limit);
        assert_eq!(split(r"\s+", "a  b c", 0), ["a", "b", "c"]);
        assert_eq!(split(",", "a,b,,", 0), ["a", "b"]);
        assert_eq!(split(",", "a,b,,", -1), ["a", "b", "", ""]);
        assert_eq!(split(",", "a,b,c", 2), ["a", "b,c"]);
        assert_eq!(split("", "abc", 0), ["a", "b", "c"]);
        assert_eq!(split(",", "", 0), [""]);
    }

    #[test]
    fn syntax_errors_and_runaway_empty_loops_are_reported_not_hung() {
        assert!(Regex::new("(abc", 0).is_err());
        assert!(Regex::new("*a", 0).is_err());
        assert!(Regex::new("[z-a]", 0).is_err());
        assert!(full(r"(a*)*b", "aaab"));
    }
}
