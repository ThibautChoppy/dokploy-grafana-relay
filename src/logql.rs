//! The small part of LogQL that a Grafana logs panel sends to this relay: one stream selector and line filters.
//!
//! ```text
//! {service="stack_name"}
//! {service=~"a|b", stream="stderr"} |= "error" != "healthcheck"
//! ```
//!
//! Anything else (regular expressions beyond alternatives of exact names, parsers, label filters) is refused with a
//! message saying what is not supported, never silently ignored. A metric query (`count_over_time(…)`, `sum by …`),
//! which Grafana sends for the volume histogram of Explore, is recognised so that it can be answered with no data.

/// Labels a stream carries: the Swarm service and the output it was written on.
pub const LABELS: [&str; 2] = ["service", "stream"];

/// What one label matcher accepts. `None` as the names means every value (`=~".+"`).
#[derive(Debug, PartialEq, Eq)]
pub struct Matcher {
    names: Option<Vec<String>>,
    negate: bool,
}

impl Matcher {
    pub fn accepts(&self, value: &str) -> bool {
        let listed = self.names.as_ref().is_none_or(|names| names.iter().any(|n| n == value));
        listed != self.negate
    }
}

/// `|= "text"` keeps the lines that contain it, `!= "text"` drops them.
#[derive(Debug, PartialEq, Eq)]
pub struct Filter {
    pub keep: bool,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Selector {
    pub service: Matcher,
    pub stream: Matcher,
    pub filters: Vec<Filter>,
}

impl Selector {
    /// Whether a line passes the line filters.
    pub fn keeps(&self, line: &str) -> bool {
        self.filters.iter().all(|f| line.contains(&f.text) == f.keep)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Query {
    Logs(Selector),
    /// A metric query: answered with an empty result.
    Metric,
    /// Grafana's data source check (« Save & test »): the instant query `vector(1)+vector(1)`, which must give 2.
    HealthCheck,
}

/// The query Grafana's Loki data source sends to test the connection.
pub const HEALTH_CHECK: &str = "vector(1)+vector(1)";

pub fn parse(query: &str) -> Result<Query, String> {
    let query = query.trim();
    if query.chars().filter(|c| !c.is_whitespace()).eq(HEALTH_CHECK.chars()) {
        return Ok(Query::HealthCheck);
    }
    match query.chars().next() {
        Some('{') => selector(query).map(Query::Logs),
        Some(c) if c.is_ascii_alphabetic() => Ok(Query::Metric),
        _ => Err("expected a stream selector such as {service=\"name\"}".into()),
    }
}

fn selector(query: &str) -> Result<Selector, String> {
    let close = closing_brace(query).ok_or("the stream selector has no closing brace")?;
    let mut service = Matcher {
        names: None,
        negate: false,
    };
    let mut stream = Matcher {
        names: None,
        negate: false,
    };
    for (label, operator, value) in split_matchers(&query[1..close])? {
        let slot = match label.as_str() {
            "service" => &mut service,
            "stream" => &mut stream,
            other => return Err(format!("unknown label {other:?}: the labels are service and stream")),
        };
        *slot = Matcher {
            names: names(operator, &value)?,
            negate: operator.starts_with('!'),
        };
    }
    Ok(Selector {
        service,
        stream,
        filters: filters(&query[close + 1..])?,
    })
}

/// Index of the brace that closes the selector, ignoring braces inside quoted values.
fn closing_brace(query: &str) -> Option<usize> {
    let mut quoted = None;
    let mut chars = query.char_indices();
    while let Some((at, c)) = chars.next() {
        match (quoted, c) {
            (Some('"'), '\\') => {
                chars.next();
            }
            (Some(q), c) if c == q => quoted = None,
            (None, '"' | '`') => quoted = Some(c),
            (None, '}') => return Some(at),
            _ => {}
        }
    }
    None
}

/// `label op "value"` items, separated by commas.
fn split_matchers(inner: &str) -> Result<Vec<(String, &'static str, String)>, String> {
    let mut items = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let name_end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .ok_or("a matcher has no value")?;
        let (name, after) = rest.split_at(name_end);
        let after = after.trim_start();
        let operator = ["=~", "!~", "!=", "="]
            .into_iter()
            .find(|op| after.starts_with(op))
            .ok_or_else(|| format!("expected =, !=, =~ or !~ after {name:?}"))?;
        let (value, after) = quoted(after[operator.len()..].trim_start())?;
        items.push((name.to_owned(), operator, value));
        rest = after.trim_start();
        if let Some(next) = rest.strip_prefix(',') {
            rest = next.trim_start();
        } else if !rest.is_empty() {
            return Err(format!("expected a comma between matchers, found {rest:?}"));
        }
    }
    Ok(items)
}

/// A double-quoted string (with `\"`, `\\`, `\n`, `\t` escapes) or a backtick string, and what follows it.
fn quoted(input: &str) -> Result<(String, &str), String> {
    let mut chars = input.char_indices();
    let open = match chars.next() {
        Some((_, c @ ('"' | '`'))) => c,
        _ => return Err(format!("expected a quoted string at {input:?}")),
    };
    let mut out = String::new();
    while let Some((at, c)) = chars.next() {
        match c {
            c if c == open => return Ok((out, &input[at + 1..])),
            '\\' if open == '"' => match chars.next().map(|(_, e)| e) {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(e @ ('"' | '\\')) => out.push(e),
                Some(e) => {
                    out.push('\\');
                    out.push(e);
                }
                None => break,
            },
            c => out.push(c),
        }
    }
    Err("a quoted string is not closed".into())
}

/// The exact names a matcher value stands for: `None` when it accepts everything (`.+`, `.*`).
fn names(operator: &str, value: &str) -> Result<Option<Vec<String>>, String> {
    if !operator.ends_with('~') {
        return Ok(Some(vec![value.to_owned()]));
    }
    let value = value.strip_prefix('^').unwrap_or(value);
    let value = value.strip_suffix('$').unwrap_or(value);
    let value = value
        .strip_prefix('(')
        .and_then(|v| v.strip_suffix(')'))
        .map_or(value, |v| v.strip_prefix("?:").unwrap_or(v));
    if value == ".+" || value == ".*" {
        return Ok(None);
    }
    value.split('|').map(literal).collect::<Result<Vec<_>, _>>().map(Some)
}

/// An alternative made of a plain name: `\.` and `\-` stand for the character itself, any other regular
/// expression syntax is refused.
fn literal(alternative: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = alternative.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(e) if !e.is_ascii_alphanumeric() => out.push(e),
                _ => return Err(format!("unsupported escape in {alternative:?}")),
            },
            '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?' | '^' | '$' => {
                return Err(format!(
                    "{alternative:?}: only alternatives of exact names (a|b) are supported in =~"
                ));
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

/// `|= "x"` and `!= "x"` after the selector.
fn filters(mut rest: &str) -> Result<Vec<Filter>, String> {
    let mut found = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(found);
        }
        let keep = match rest.get(..2) {
            Some("|=") => true,
            Some("!=") => false,
            Some("|~" | "!~") => return Err("regular-expression line filters are not supported: use |= or !=".into()),
            _ => {
                return Err(format!(
                    "unsupported after the selector: {rest:?} (only |= and != are supported)"
                ));
            }
        };
        let (text, after) = quoted(rest[2..].trim_start())?;
        found.push(Filter { keep, text });
        rest = after;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logs(query: &str) -> Selector {
        match parse(query) {
            Ok(Query::Logs(s)) => s,
            other => panic!("{query}: {other:?}"),
        }
    }

    #[test]
    fn one_service() {
        let s = logs(r#"{service="stack_banc"}"#);
        assert!(s.service.accepts("stack_banc") && !s.service.accepts("other"));
        assert!(s.stream.accepts("stderr") && s.keeps("anything"));
    }

    #[test]
    fn alternatives_and_everything() {
        let s = logs(r#"{service=~"a|b.c", stream="stderr"}"#);
        assert!(s.service.accepts("a") && s.service.accepts("b.c") && !s.service.accepts("c"));
        assert!(s.stream.accepts("stderr") && !s.stream.accepts("stdout"));
        assert!(logs(r#"{service=~".+"}"#).service.accepts("whatever"));
        assert!(logs(r#"{service=~"(a|b)"}"#).service.accepts("b"));
        assert!(logs(r#"{service=~"^(?:a\-1|b\.c)$"}"#).service.accepts("a-1"));
        assert!(logs(r#"{service=~"^(?:a\-1|b\.c)$"}"#).service.accepts("b.c"));
    }

    #[test]
    fn negative_matchers() {
        let s = logs(r#"{service!="a", stream!~"stdout"}"#);
        assert!(!s.service.accepts("a") && s.service.accepts("b"));
        assert!(!s.stream.accepts("stdout") && s.stream.accepts("stderr"));
    }

    #[test]
    fn line_filters() {
        let s = logs(r#"{service="a"} |= "error" != "health \"check\"" |= ``"#);
        assert!(s.keeps("an error"));
        assert!(!s.keeps("an error: health \"check\""));
        assert!(!s.keeps("fine"));
        assert!(logs(r#"{service="a"} |= """#).keeps("any line"));
    }

    #[test]
    fn braces_inside_a_value() {
        assert!(logs(r#"{service="a}b"} |= "{x}""#).service.accepts("a}b"));
    }

    #[test]
    fn metric_queries_are_recognised() {
        for q in [
            r#"sum by (service) (count_over_time({service="a"}[1m]))"#,
            r#"count_over_time({service=~".+"}[5m])"#,
            r#"rate({service="a"}[1m])"#,
        ] {
            assert_eq!(parse(q), Ok(Query::Metric), "{q}");
        }
        for q in ["vector(1)+vector(1)", " vector(1) + vector(1) "] {
            assert_eq!(parse(q), Ok(Query::HealthCheck), "{q}");
        }
    }

    #[test]
    fn what_is_not_supported_is_said() {
        for (query, said) in [
            (r#"{pod="a"}"#, "unknown label"),
            (r#"{service=~"a.*b"}"#, "alternatives of exact names"),
            (r#"{service=~"a+"}"#, "alternatives of exact names"),
            (r#"{service="a"} |~ "x""#, "regular-expression"),
            (r#"{service="a"} | json"#, "only |= and !="),
            (r#"{service="a""#, "closing brace"),
            (r#"{service="a} |= "x""#, "closing brace"),
            (r#"{service=a}"#, "quoted string"),
            (r#"{service="a" stream="b"}"#, "comma"),
            (r#"{service="a"} |= "open"#, "not closed"),
            ("", "stream selector"),
            ("12", "stream selector"),
        ] {
            let error = parse(query).expect_err(query);
            assert!(error.contains(said), "{query}: {error}");
        }
    }
}
