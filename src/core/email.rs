//! Email-shape detection and masking, shared by every output that must not
//! carry an email address.
//!
//! Why: `tga linear match-report` must never print one (#280), and the
//! description `tga jira sync` stores must never hold one. One rule in one
//! place keeps the two from drifting.
//! What: [`is_email_token`] is the rule; [`contains_email`] and
//! [`mask_emails`] apply it per whitespace-separated token.
//! Test: `tests` below.

/// Placeholder [`mask_emails`] writes in place of an address. One word, so
/// a masked text has the same word count as the original.
pub const EMAIL_PLACEHOLDER: &str = "email";

/// Whether one whitespace-free token is an email address: `local@domain`
/// with a non-empty local part, a non-empty domain and no second `@`, after
/// stripping the `<>()"',;.:` an address is often wrapped in or followed by.
/// A single-label domain (`jdoe@corp`) counts.
#[must_use]
pub fn is_email_token(token: &str) -> bool {
    let t = token.trim_matches(|c: char| "<>()\"',;.:".contains(c));
    let t = t.strip_prefix("mailto:").unwrap_or(t);
    t.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    })
}

/// Whether any whitespace-separated token of `s` is an email address.
#[must_use]
pub fn contains_email(s: &str) -> bool {
    s.split_whitespace().any(is_email_token)
}

/// `s` with every email-shaped token replaced by [`EMAIL_PLACEHOLDER`].
///
/// Tokens are rejoined with single spaces, so the word count is preserved
/// and the result has no address in any form.
#[must_use]
pub fn mask_emails(s: &str) -> String {
    s.split_whitespace()
        .map(|t| {
            if is_email_token(t) {
                EMAIL_PLACEHOLDER
            } else {
                t
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_addresses_but_not_names() {
        for s in [
            "someone@example.com",
            " a.b@x.org ",
            "Ghost <ghost@example.net>",
            "x@localhost",
            "jdoe@corp",
            "mail help@example.com.",
        ] {
            assert!(contains_email(s), "{s}");
        }
        for s in ["Ada Lovelace", "Team @ Org", "ada-gh", "@handle", "a@b@c"] {
            assert!(!contains_email(s), "{s}");
        }
    }

    #[test]
    fn mask_replaces_each_address_with_one_word() {
        assert_eq!(
            mask_emails("Mail help@example.com, then <ops@example.com>"),
            "Mail email then email"
        );
        assert_eq!(mask_emails("no address here"), "no address here");
    }
}
