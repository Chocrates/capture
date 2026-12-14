//! Does an agent's text hold a secret? Judged by values, not vocabulary.
//!
//! An agent's write is refused when its text looks like it carries a secret
//! (an-agent-keeps-notes-through-the-cli D3). That check first borrowed
//! `slug::looks_like_credential`, which is built to over-flag: it names a slug,
//! and a slug that says too little costs nothing. Refusing a write costs the
//! whole note, and the keyword list ("auth", "token", "credential") refused a
//! deploy checklist that mentioned an Okta login check, the post-deploy
//! results, and the page reporting those refusals, six times in one session
//! (agent-use feedback 21, 2026-12-11). None of them held a secret.
//!
//! So this looks for the secret itself: a private key block, a password inside
//! a connection string, a value assigned to a secret-named key, a token after
//! `Bearer`, a known key prefix, or a long random-looking run that is not a
//! plain hex hash. Words about sign-in are fine; a value that would let
//! someone sign in is not.
//!
//! The slug predicate is untouched: it is frozen (tests/golden.rs), and the
//! person's own text is still only flagged by it, never refused.

/// What tripped the check, said so an agent can reword once instead of
/// guessing. Never carries the value itself, only where it is and its shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Which rule fired, in words.
    pub rule: &'static str,
    /// 1-based line of the text it was found on.
    pub line: usize,
    /// The start of the offending token, cut short and masked.
    pub hint: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} on line {} of the note as it would be saved, starting \"{}\"",
            self.rule, self.line, self.hint
        )
    }
}

/// Key names whose value is a secret when one is assigned to them.
const SECRET_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "access_key",
    "private_key",
    "client_secret",
    "credential",
    "credentials",
    "auth",
];

/// Prefixes of keys issued by well-known services.
const KEY_PREFIXES: &[(&str, usize)] = &[
    ("akia", 16), // AWS access key id
    ("asia", 16), // AWS temporary key id
    ("ghp_", 20), // GitHub personal token
    ("gho_", 20), // GitHub OAuth token
    ("ghs_", 20), // GitHub app token
    ("github_pat_", 20),
    ("glpat-", 16), // GitLab
    ("xoxb-", 16),  // Slack
    ("xoxp-", 16),
    ("sk-", 20), // OpenAI-style, Stripe secret
    ("sk_live_", 16),
    ("aiza", 30), // Google API key
];

/// The first thing in `text` that looks like a secret, if any.
pub fn find(text: &str) -> Option<Finding> {
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let lower = line.to_lowercase();

        if lower.contains("-----begin") && lower.contains("private key") {
            return Some(at("a private key block", n, "-----BEGIN"));
        }
        if let Some(tok) = connection_password(line) {
            return Some(at("a password inside a connection string", n, &tok));
        }
        if let Some(tok) = assigned_secret(line) {
            return Some(at("a value assigned to a secret-named key", n, &tok));
        }
        if let Some(tok) = bearer(line) {
            return Some(at("a bearer token", n, &tok));
        }
        for raw in line.split_whitespace() {
            let tok = trim(raw);
            if let Some(found) = known_prefix(tok) {
                return Some(at(found, n, tok));
            }
            if random_looking(tok) {
                return Some(at("a long random-looking string", n, tok));
            }
        }
    }
    None
}

fn at(rule: &'static str, line: usize, tok: &str) -> Finding {
    Finding {
        rule,
        line,
        hint: mask(tok),
    }
}

/// Enough of the token to find it, never enough to use it.
fn mask(tok: &str) -> String {
    let head: String = tok.chars().take(2).collect();
    if tok.chars().count() > 2 {
        format!("{head}…")
    } else {
        head
    }
}

fn trim(tok: &str) -> &str {
    tok.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '<' | '>' | '.'
        )
    })
}

/// `scheme://user:password@host`: the colon inside the userinfo is the tell.
/// `https://host/openid/login` and `git@github.com` are not.
fn connection_password(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(i) = rest.find("://") {
        let after = &rest[i + 3..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(after.len());
        let authority = &after[..end];
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            if let Some(colon) = userinfo.find(':') {
                let pw = &userinfo[colon + 1..];
                if !pw.is_empty() && !placeholder(pw) {
                    return Some(pw.to_string());
                }
            }
        }
        rest = after;
    }
    None
}

/// `PASSWORD=hunter2`, `api_key: sk...`, `"client_secret": "..."`.
fn assigned_secret(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'=' && b != b':' {
            continue;
        }
        // `://` is a URL, `==` and `:=`-free comparisons are prose or code.
        if line[i..].starts_with("://") || line[i..].starts_with("==") {
            continue;
        }
        let key = line[..i]
            .trim_end()
            .trim_end_matches(['"', '\''])
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !secret_key(&key) {
            continue;
        }
        let value = line[i + 1..]
            .split_whitespace()
            .next()
            .map(trim)
            .unwrap_or("");
        if value.len() >= 6
            && !placeholder(value)
            && !value.chars().all(|c| c.is_ascii_alphabetic())
        {
            return Some(value.to_string());
        }
        // A plain word after the key ("auth: okta", "token: rotated") is
        // prose, not a value worth stealing.
    }
    None
}

fn secret_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    SECRET_KEYS.iter().any(|k| {
        key == *k
            || key.ends_with(&format!("_{k}"))
            || key.ends_with(&format!("-{k}"))
            || key.starts_with(&format!("{k}_"))
    })
}

/// A value that stands in for one: `<token>`, `${PASSWORD}`, `xxx`, `***`.
fn placeholder(v: &str) -> bool {
    let v = v.trim_matches(['"', '\'']);
    v.starts_with('<')
        || v.starts_with('$')
        || v.starts_with('{')
        || v.starts_with('%')
        || v.chars().all(|c| matches!(c, 'x' | 'X' | '*' | '.' | '…'))
        || matches!(
            v.to_ascii_lowercase().as_str(),
            "redacted" | "changeme" | "example" | "none" | "null" | "true" | "false"
        )
}

fn bearer(line: &str) -> Option<String> {
    let lower = line.to_lowercase();
    let i = lower.find("bearer ")?;
    let tok = line[i + 7..].split_whitespace().next().map(trim)?;
    (tok.len() >= 16 && !placeholder(tok)).then(|| tok.to_string())
}

fn known_prefix(tok: &str) -> Option<&'static str> {
    let lower = tok.to_ascii_lowercase();
    for (prefix, min_rest) in KEY_PREFIXES {
        if let Some(rest) = lower.strip_prefix(prefix)
            && rest.len() >= *min_rest
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            && rest.chars().any(|c| c.is_ascii_digit())
        {
            return Some("a key with a known service prefix");
        }
    }
    None
}

/// Base64 or a raw token: 24+ characters, letters and digits mixed, both
/// cases. Lower-case hex is a hash or a digest (commits, image digests) and
/// is what notes about deploys are full of, so it passes; so do slugs and
/// paths, which break on `-` and `/`.
fn random_looking(tok: &str) -> bool {
    if tok.len() < 24 {
        return false;
    }
    if !tok
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=' || c == '_')
    {
        return false;
    }
    if tok.contains('/') && !tok.contains('+') && !tok.ends_with('=') {
        // A path (`docs/specs/whatever`) rather than base64.
        return false;
    }
    let digits = tok.chars().filter(char::is_ascii_digit).count();
    let upper = tok.chars().filter(char::is_ascii_uppercase).count();
    let lower = tok.chars().filter(char::is_ascii_lowercase).count();
    if digits == 0 || upper == 0 || lower == 0 {
        return false;
    }
    // CamelCaseIdentifiersLikeThis2 have few digits and long runs of letters.
    digits * 8 >= tok.len() || upper * 4 >= tok.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the 2026-12-11 deploy session was refused for, or close to it.
    #[test]
    fn talk_about_sign_in_is_not_a_secret() {
        for text in [
            "Check the /openid/* load-balancer path answers 302 to the Okta login",
            "The migration creates the anek-cli login client",
            "Okta authentication check passed after deploy",
            "The secret check refused this note; the word credential tripped it",
            "auth: okta",
            "token: rotated yesterday, see ticket",
            "Rotate the API token before Friday",
            "commit 4302804a9f1c2b7d8e6f5a4b3c2d1e0f9a8b7c6d deployed",
            "image sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "digest 0123456789abcdef",
            "see docs/specs/an-agent-keeps-notes-through-the-cli/design.md",
            "https://login.example.com/openid/connect/authorize?client_id=anek-cli",
            "git@github.com:Chocrates/capture.git",
            "PASSWORD=<from the vault>",
            "DB_PASSWORD=${DB_PASSWORD}",
            "pr-2154-hrns-880-review and 2154-hrns-review-fico-w6e4dabhkh",
            "UserAuthenticationServiceFactory is the class to look at",
        ] {
            assert_eq!(find(text), None, "refused: {text}");
        }
    }

    #[test]
    fn secrets_are_found_and_named() {
        for (text, rule) in [
            ("-----BEGIN RSA PRIVATE KEY-----", "a private key block"),
            (
                "postgres://admin:hunter22@db.internal/prod",
                "a password inside a connection string",
            ),
            (
                "DB_PASSWORD=hunter22",
                "a value assigned to a secret-named key",
            ),
            (
                "  \"client_secret\": \"9f8e7d6c5b4a\"",
                "a value assigned to a secret-named key",
            ),
            (
                "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
                "a bearer token",
            ),
            (
                "key AKIAIOSFODNN7EXAMPLE",
                "a key with a known service prefix",
            ),
            (
                "use ghp_aB3dE5fG7hI9jK1lM3nO5pQ7rS9tU1vW3xY5",
                "a key with a known service prefix",
            ),
            (
                "blob dGhpcyBpcyBhIHNlY3JldCB2YWx1ZTEyMzQ1Ng==",
                "a long random-looking string",
            ),
        ] {
            let f = find(text).unwrap_or_else(|| panic!("missed: {text}"));
            assert_eq!(f.rule, rule, "{text}");
        }
    }

    #[test]
    fn the_finding_names_the_line_and_never_the_value() {
        let f = find("deploy notes\nall fine\nDB_PASSWORD=hunter22").unwrap();
        assert_eq!(f.line, 3);
        assert!(!f.hint.contains("hunter22"), "{}", f.hint);
        assert!(f.to_string().contains("line 3"));
    }
}
