//! Security-focused logging and error message sanitization
//!
//! This module provides utilities to automatically redact sensitive information
//! from error messages and logs, including:
//! - URLs with embedded credentials (any protocol: redis://, postgres://, http://, etc.)
//! - HTTP(S)/WS(S) URL paths, queries, and fragments (api-key / path-token RPC providers)
//! - Long hex strings (potential private keys)

use regex::Regex;
use std::sync::LazyLock;

/// Regex patterns for detecting sensitive data
static URL_WITH_CREDENTIALS_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    // Generic URL pattern with embedded credentials or token-only userinfo:
    // protocol://user:password@host or protocol://token@host.
    Regex::new(r#"(?i:[a-z][a-z0-9+.-]*)://[^@\s/?#"]+@(?:[^\s"]*[^\s)'".,;!\]\\])?"#)
        .expect("Failed to create url regex pattern")
});

static HTTP_URL_PATH_QUERY_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    // HTTP(S)/WS(S) URLs where the secret lives in the path, query, or fragment rather than
    // userinfo (e.g. Helius `?api-key=`, QuickNode/Alchemy path tokens). Keeps the
    // scheme+host for debugging context and redacts everything after it.
    Regex::new(r#"((?i:https?|wss?)://[^/?#\s"]+)[/?#](?:[^\s"]*[^\s)'".,;!\]\\])?"#)
        .expect("Failed to create http url path/query regex pattern")
});

static HEX_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    // Long hex strings (likely keys/hashes) - 32+ chars, with optional 0x prefix
    Regex::new(r"(?:0x)?[0-9a-fA-F]{32,}").expect("Failed to create hex regex pattern")
});

/// Sanitizes a message by redacting sensitive information
pub fn sanitize_message(message: &str) -> String {
    let result = URL_WITH_CREDENTIALS_PATTERN.replace_all(message, "[REDACTED_URL]");
    let result = HTTP_URL_PATH_QUERY_PATTERN.replace_all(&result, "${1}[REDACTED_PATH]");
    HEX_PATTERN.replace_all(&result, "[REDACTED_HEX]").into_owned()
}

/// Sanitizes an error message by redacting sensitive data
#[macro_export]
macro_rules! sanitize_error {
    ($error:expr) => {{
        $crate::sanitize::sanitize_message(&format!("{:#}", $error))
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_url_with_credentials_redis() {
        let msg = "Failed to connect to redis://user:password@localhost:6379";
        let sanitized = sanitize_message(msg);
        assert!(sanitized.contains("[REDACTED_URL]"));
        assert!(!sanitized.contains("password"));
        assert!(!sanitized.contains("redis://user:"));
        assert!(sanitized.contains("Failed to connect to"));
    }

    #[test]
    fn test_sanitize_url_with_credentials_http() {
        let msg = "Request failed: https://user:token@api.example.com/endpoint";
        let sanitized = sanitize_message(msg);
        assert!(sanitized.contains("[REDACTED_URL]"));
        assert!(!sanitized.contains("token"));
        assert!(!sanitized.contains("https://user:"));
    }

    #[test]
    fn test_sanitize_url_with_credentials_postgres() {
        let msg = "DB error: postgres://admin:secret123@db.internal:5432/mydb";
        let sanitized = sanitize_message(msg);
        assert!(sanitized.contains("[REDACTED_URL]"));
        assert!(!sanitized.contains("admin"));
        assert!(!sanitized.contains("secret123"));
    }

    #[test]
    fn test_sanitize_url_api_key_query() {
        let msg =
            "error sending request for url (https://devnet.helius-rpc.com/?api-key=abc-123-secret)";
        let sanitized = sanitize_message(msg);
        assert!(!sanitized.contains("api-key"));
        assert!(!sanitized.contains("abc-123-secret"));
        assert!(sanitized.contains("https://devnet.helius-rpc.com[REDACTED_PATH]"));
    }

    #[test]
    fn test_sanitize_url_path_token() {
        let msg = "Request failed: https://name.solana-devnet.quiknode.pro/SECRETTOKEN/";
        let sanitized = sanitize_message(msg);
        assert!(!sanitized.contains("SECRETTOKEN"));
        assert!(sanitized.contains("https://name.solana-devnet.quiknode.pro[REDACTED_PATH]"));
    }

    #[test]
    fn test_sanitize_url_alchemy_path_key() {
        let msg = "transport error: https://solana-devnet.g.alchemy.com/v2/myalchemykey";
        let sanitized = sanitize_message(msg);
        assert!(!sanitized.contains("myalchemykey"));
        assert!(sanitized.contains("https://solana-devnet.g.alchemy.com[REDACTED_PATH]"));
    }

    #[test]
    fn test_sanitize_preserves_public_url_without_path() {
        let msg = "failed to reach https://api.devnet.solana.com";
        let sanitized = sanitize_message(msg);
        assert_eq!(sanitized, "failed to reach https://api.devnet.solana.com");
    }

    #[test]
    fn test_sanitize_preserves_trailing_prose_punctuation() {
        let msg = "failed to send request to https://node.example.com/secret, please retry";
        let sanitized = sanitize_message(msg);
        assert!(!sanitized.contains("/secret"));
        assert!(sanitized.contains("https://node.example.com[REDACTED_PATH], please retry"));
    }

    #[test]
    fn test_sanitize_url_with_dotted_path_and_query() {
        for msg in [
            "error for url (https://rpc.example.com/v1.0?api-key=QUERYSECRET)",
            "error for url (https://rpc.example.com/v1.0/x.y?api-key=QUERYSECRET)",
            "error for url (https://rpc.example.com/path.jwt.QUERYSECRET)",
            "error for url (https://rpc.example.com/?api-key=abc.QUERYSECRET)",
        ] {
            let sanitized = sanitize_message(msg);
            assert!(!sanitized.contains("QUERYSECRET"), "leaked in {sanitized}");
            assert!(!sanitized.contains("api-key"), "leaked in {sanitized}");
            assert_eq!(sanitized, "error for url (https://rpc.example.com[REDACTED_PATH])");
        }
    }

    #[test]
    fn test_sanitize_hex_string() {
        let msg = "Key: 0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        let sanitized = sanitize_message(msg);
        assert!(sanitized.contains("[REDACTED_HEX]"));
    }

    #[test]
    fn test_sanitize_error_macro() {
        let err = anyhow::anyhow!("error with https://rpc.example.com/?api-key=secret");
        let sanitized = sanitize_error!(err);
        assert!(!sanitized.contains("secret"));
        assert!(sanitized.contains("[REDACTED_PATH]"));
    }

    #[test]
    fn test_sanitize_url_with_token_only_userinfo() {
        let msg =
            "error sending request for url (https://SECRET_TOKEN@rpc.example.com/v2/key, please retry)";
        let sanitized = sanitize_message(msg);
        assert!(!sanitized.contains("SECRET_TOKEN"));
        assert!(!sanitized.contains("v2/key"));
        assert_eq!(sanitized, "error sending request for url ([REDACTED_URL], please retry)");
    }

    #[test]
    fn test_sanitize_url_edge_cases_ipv6_delimiters_uppercase_and_fragments() {
        let ipv6 = "https://user:pass@[::1]:8899/secret-path?api-key=TOP_SECRET";
        assert_eq!(sanitize_message(ipv6), "[REDACTED_URL]");

        let parens = "error for url (https://rpc.example.com/?filter=(a)&api-key=SECRET)";
        assert_eq!(
            sanitize_message(parens),
            "error for url (https://rpc.example.com[REDACTED_PATH])"
        );

        let brackets = "https://rpc.example.com/?ids=[1]&api-key=SECRET";
        assert_eq!(sanitize_message(brackets), "https://rpc.example.com[REDACTED_PATH]");

        let upper_creds = "HTTPS://user:SECRET@rpc.example.com/path";
        assert_eq!(sanitize_message(upper_creds), "[REDACTED_URL]");

        let upper_query = "HTTPS://rpc.example.com/?api-key=SECRET";
        assert_eq!(sanitize_message(upper_query), "HTTPS://rpc.example.com[REDACTED_PATH]");

        let empty_host = "builder error for url (https://user:SECRET@)";
        assert_eq!(sanitize_message(empty_host), "builder error for url ([REDACTED_URL])");

        let fragment = "https://rpc.example.com#SECRET";
        assert_eq!(sanitize_message(fragment), "https://rpc.example.com[REDACTED_PATH]");

        assert_eq!(sanitize_message("https://h/a)b/SECRET"), "https://h[REDACTED_PATH]");
        assert_eq!(sanitize_message("https://h/a]b/SECRET"), "https://h[REDACTED_PATH]");
        assert_eq!(sanitize_message("https://h/a'b/SECRET"), "https://h[REDACTED_PATH]");
    }

    #[test]
    fn test_sanitize_preserves_neighboring_fields_in_compact_json() {
        let path_json = r#"{"data":"https://rpc.example.com/key","message":"denied"}"#;
        assert_eq!(
            sanitize_message(path_json),
            r#"{"data":"https://rpc.example.com[REDACTED_PATH]","message":"denied"}"#
        );

        let parens_brackets_json = r#"{"data":"https://rpc.example.com/?filter=(a)&ids=[1]&api-key=SECRET","message":"denied"}"#;
        assert_eq!(
            sanitize_message(parens_brackets_json),
            r#"{"data":"https://rpc.example.com[REDACTED_PATH]","message":"denied"}"#
        );

        let creds_json = r#"{"data":"https://user:pass@rpc.example.com/key","message":"denied"}"#;
        assert_eq!(sanitize_message(creds_json), r#"{"data":"[REDACTED_URL]","message":"denied"}"#);

        let pathless_email_json = r#"{"url":"https://rpc.example.com","email":"a@b.com"}"#;
        assert_eq!(sanitize_message(pathless_email_json), pathless_email_json);

        let nested_escaped_json =
            r#"{"error":"{\"data\":\"https://rpc.example.com/key\",\"message\":\"denied\"}"}"#;
        assert_eq!(
            sanitize_message(nested_escaped_json),
            r#"{"error":"{\"data\":\"https://rpc.example.com[REDACTED_PATH]\",\"message\":\"denied\"}"}"#
        );

        let apostrophe_query = "https://rpc.example.com/?note=a'b&api-key=TOP_SECRET";
        assert_eq!(sanitize_message(apostrophe_query), "https://rpc.example.com[REDACTED_PATH]");

        let apostrophe_creds = "https://user:p'ass@rpc.example.com/secret";
        assert_eq!(sanitize_message(apostrophe_creds), "[REDACTED_URL]");
    }

    #[test]
    fn test_sanitize_stops_at_raw_double_quote_and_redacts_percent_encoded_quote() {
        assert_eq!(sanitize_message(r#"https://u:p"w@host/x"#), r#"https://u:p"w@host/x"#);
        assert_eq!(sanitize_message("https://u:p%22w@host/x"), "[REDACTED_URL]");
        assert_eq!(
            sanitize_message(r#"https://host.com?api-key="SECRET"#),
            r#"https://host.com[REDACTED_PATH]"SECRET"#
        );
        assert_eq!(
            sanitize_message("https://host.com/?api-key=%22SECRET"),
            "https://host.com[REDACTED_PATH]"
        );
    }

    #[test]
    fn test_sanitize_websocket_url_path_query() {
        let msg = "ws error for url (wss://devnet.helius-rpc.com/?api-key=WS_SECRET)";
        let sanitized = sanitize_message(msg);
        assert!(!sanitized.contains("WS_SECRET"));
        assert!(!sanitized.contains("api-key"));
        assert_eq!(sanitized, "ws error for url (wss://devnet.helius-rpc.com[REDACTED_PATH])");

        assert_eq!(sanitize_message("ws://h/?api-key=S"), "ws://h[REDACTED_PATH]");
        assert_eq!(sanitize_message("WSS://h/x"), "WSS://h[REDACTED_PATH]");
    }

    #[test]
    fn test_sanitize_error_macro_preserves_cause_chain() {
        let root = anyhow::anyhow!("connection refused to https://rpc.example.com/?api-key=secret");
        let wrapped = root.context("RPC request failed");
        let sanitized = sanitize_error!(wrapped);
        assert!(
            sanitized.contains("RPC request failed: connection refused to https://rpc.example.com")
        );
        assert!(!sanitized.contains("secret"));
        assert!(sanitized.contains("[REDACTED_PATH]"));
    }
}
