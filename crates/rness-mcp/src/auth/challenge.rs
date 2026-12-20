//! `WWW-Authenticate` parsing (RFC 9110 §11.6.1): one or more challenges,
//! each a scheme followed by `token68` or comma-separated auth-params
//! whose values are tokens or quoted strings.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// Lowercased scheme (`bearer`, `basic`…).
    pub scheme: String,
    /// Lowercased parameter names → unescaped values.
    pub params: HashMap<String, String>,
}

/// The parts of a `Bearer` challenge MCP authorization uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BearerChallenge {
    pub resource_metadata: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
}

/// The first `Bearer` challenge among all `WWW-Authenticate` header values.
pub fn bearer<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<BearerChallenge> {
    values
        .into_iter()
        .flat_map(parse)
        .find(|c| c.scheme == "bearer")
        .map(|c| BearerChallenge {
            resource_metadata: c.params.get("resource_metadata").cloned(),
            scope: c
                .params
                .get("scope")
                .cloned()
                .filter(|s| !s.trim().is_empty()),
            error: c.params.get("error").cloned(),
        })
}

fn is_tchar(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

struct Cursor<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.i += 1;
        }
    }
    fn skip_ws_commas(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | ',')) {
            self.i += 1;
        }
    }
    fn token(&mut self) -> &'a str {
        let start = self.i;
        while self.peek().is_some_and(is_tchar) {
            self.i += 1;
        }
        &self.s[start..self.i]
    }
    fn quoted(&mut self) -> String {
        // At the opening quote.
        self.i += 1;
        let mut out = String::new();
        while let Some(c) = self.peek() {
            self.i += c.len_utf8();
            match c {
                '"' => return out,
                '\\' => {
                    if let Some(next) = self.peek() {
                        self.i += next.len_utf8();
                        out.push(next);
                    }
                }
                c => out.push(c),
            }
        }
        out
    }
}

/// Parse one header value into its challenges. Malformed tails are
/// dropped, never panicked on.
pub fn parse(header: &str) -> Vec<Challenge> {
    let mut out: Vec<Challenge> = Vec::new();
    let mut cur = Cursor { s: header, i: 0 };
    loop {
        cur.skip_ws_commas();
        let start = cur.i;
        let word = cur.token();
        if word.is_empty() {
            break;
        }
        cur.skip_ws();
        if cur.peek() == Some('=') && !out.is_empty() {
            // `name=value` continues the current challenge, unless it is
            // a token68 tail like `abc==` (handled by the scheme branch).
            cur.i += 1;
            cur.skip_ws();
            let value = if cur.peek() == Some('"') {
                cur.quoted()
            } else {
                cur.token().to_string()
            };
            out.last_mut()
                .expect("non-empty")
                .params
                .insert(word.to_ascii_lowercase(), value);
            continue;
        }
        if cur.peek() == Some('=') {
            // Parameter with no challenge before it: malformed, stop.
            let _ = start;
            break;
        }
        // A new challenge. Skip an optional token68 (`scheme abc123==`).
        out.push(Challenge {
            scheme: word.to_ascii_lowercase(),
            params: HashMap::new(),
        });
        let save = cur.i;
        let t68 = cur.token();
        if !t68.is_empty() {
            let mut eq = false;
            while cur.peek() == Some('=') {
                cur.i += 1;
                eq = true;
            }
            cur.skip_ws();
            if eq && matches!(cur.peek(), None | Some(',')) {
                continue; // token68 consumed
            }
            cur.i = save; // it was the first auth-param name
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_and_atlassian_challenges() {
        let linear = r#"Bearer realm="OAuth", resource_metadata="https://mcp.linear.app/.well-known/oauth-protected-resource/mcp", scope="read write""#;
        let b = bearer([linear]).unwrap();
        assert_eq!(
            b.resource_metadata.as_deref(),
            Some("https://mcp.linear.app/.well-known/oauth-protected-resource/mcp")
        );
        assert_eq!(b.scope.as_deref(), Some("read write"));
        let atlassian = r#"Bearer resource_metadata="https://mcp.atlassian.com/.well-known/oauth-protected-resource/v2/mcp""#;
        let b = bearer([atlassian]).unwrap();
        assert!(b.scope.is_none());
        assert!(b.resource_metadata.unwrap().ends_with("/v2/mcp"));
    }

    #[test]
    fn multiple_challenges_token68_escapes_and_case() {
        let h = r#"Basic realm="a, b", Negotiate abc123==, BEARER Error="insufficient_scope", Scope="x \"y\"""#;
        let all = parse(h);
        assert_eq!(
            all.iter().map(|c| c.scheme.as_str()).collect::<Vec<_>>(),
            ["basic", "negotiate", "bearer"]
        );
        assert_eq!(all[0].params["realm"], "a, b");
        let b = bearer([h]).unwrap();
        assert_eq!(b.error.as_deref(), Some("insufficient_scope"));
        assert_eq!(b.scope.as_deref(), Some(r#"x "y""#));
        // Across separate header values.
        assert!(bearer(["Basic realm=x", "Bearer scope=read"]).is_some());
        assert!(bearer(["Basic realm=x"]).is_none());
    }

    #[test]
    fn malformed_input_never_panics() {
        for h in [
            "",
            ",,,",
            "=x",
            "Bearer =",
            "Bearer scope=\"unterminated",
            "Bearer é=ü",
            "Bearer a=b=c",
        ] {
            let _ = parse(h);
        }
        assert_eq!(bearer(["Bearer"]).unwrap(), BearerChallenge::default());
    }
}
