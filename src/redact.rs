//! Secret redaction for anything that echoes Vast API replies.

use std::sync::LazyLock;

use regex::Regex;

use crate::pyjson::Value;

pub const REDACTED: &str = "REDACTED";

// Key names Vast treats as secrets (mirrors vastai's support-bundle SENSITIVE_KEY_RE).
static SECRET_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)api[_-]?key|token|secret|password|passwd|authorization").unwrap()
});
// A secret-named key, then its value: a double- or single-quoted value up to
// the closing quote, or one unquoted token. An HTTP auth scheme word (IANA's
// registry plus the common `Token` and `Bot`) before the value is kept and
// the credential after it redacted.
static SECRET_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    const SCHEME: &str = r"(?:basic|bearer|bot|concealed|digest|dpop|gnap|hoba|mutual|negotiate|oauth|privatetoken|scram-sha-1|scram-sha-256|token|vapid|aws4-hmac-sha256)\s+";
    Regex::new(&format!(
        r#"(?i)([\w-]*(?:api[_-]?key|token|secret|password|passwd|authorization)[\w-]*["']?\s*[:=]\s*)(?:"((?:{SCHEME})?)[^"\n]+("?)|'((?:{SCHEME})?)[^'\n]+('?)|((?:{SCHEME})?)[^\s,;'"}}\]]+)"#
    ))
    .unwrap()
});

/// Every secret-looking field or assignment replaced by REDACTED.
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Dict(dict) => Value::Dict(
            dict.iter()
                .map(|(key, item)| {
                    let item = if SECRET_KEY.is_match(key) {
                        Value::str(REDACTED)
                    } else {
                        redact(item)
                    };
                    (key.clone(), item)
                })
                .collect(),
        ),
        // Vast reports env vars as [name, value] pairs, e.g. extra_env.
        Value::List(items) => match items.as_slice() {
            [Value::Str(name), _] if SECRET_KEY.is_match(name) => {
                Value::List(vec![Value::Str(name.clone()), Value::str(REDACTED)])
            }
            _ => Value::List(items.iter().map(redact).collect()),
        },
        Value::Str(s) => Value::Str(redact_text(s)),
        other => other.clone(),
    }
}

/// `redact` for a plain string.
pub fn redact_text(text: &str) -> String {
    SECRET_ASSIGNMENT
        .replace_all(text, |c: &regex::Captures| {
            let group = |i| c.get(i).map_or("", |m| m.as_str());
            let (quote, scheme, close) = if c.get(2).is_some() {
                ("\"", group(2), group(3))
            } else if c.get(4).is_some() {
                ("'", group(4), group(5))
            } else {
                ("", group(6), "")
            };
            format!("{}{quote}{scheme}{REDACTED}{close}", group(1))
        })
        .into_owned()
}
