//! The one audited place where an argv becomes a shell string.
//!
//! `ssh host a b c` does not pass an argv: it joins the words with spaces and
//! hands the result to the remote user's login shell (`$SHELL -c …`). So a
//! remote command must be quoted so that *any* plausible login shell splits it
//! back into exactly the original argv. Everything else in Jacquard passes
//! argv arrays and never builds shell strings (DESIGN.md §16).
//!
//! Each argument is either left bare (only when every character is in a
//! conservative set that no supported shell treats specially) or wrapped in
//! single quotes, with embedded `'` written as `'\''`. That is correct for
//! POSIX sh, bash, dash, zsh and fish, given two refusals:
//! - NUL, which no argv can carry;
//! - backslash, which fish interprets inside single quotes (`\\`, `\'`).
//!
//! Store paths, unit names and the commands Jacquard runs never contain
//! either, so refusing them costs nothing and keeps the rule simple.
//!
//! tend: Jacquard / Libraries / Activation / Quoting

/// An argument that can't be passed through a remote shell safely.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuoteError {
    /// NUL can't appear in an argv at all.
    #[error("argument contains a NUL byte: {0:?}")]
    Nul(String),
    /// Backslash means different things in single quotes across shells.
    #[error("argument contains a backslash, which can't be quoted portably: {0:?}")]
    Backslash(String),
}

/// Characters that are literal in every supported shell anywhere in a
/// word. Deliberately excludes `~ = % ! # * ? [ ] { } $ ;` and friends.
fn is_bare(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '+' | ',')
}

/// Quote one argument for a remote shell.
pub fn quote(arg: &str) -> Result<String, QuoteError> {
    if arg.contains('\0') {
        return Err(QuoteError::Nul(arg.to_owned()));
    }
    if arg.contains('\\') {
        return Err(QuoteError::Backslash(arg.to_owned()));
    }
    // `=` is literal except as a word's first character (zsh `=cmd`).
    let bare =
        !arg.is_empty() && arg.chars().all(|c| is_bare(c) || c == '=') && !arg.starts_with('=');
    if bare {
        return Ok(arg.to_owned());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for c in arg.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Quote every argument and join them with spaces: the single string to
/// give `ssh` as its remote command.
pub fn join<S: AsRef<str>>(argv: &[S]) -> Result<String, QuoteError> {
    let words = argv
        .iter()
        .map(|a| quote(a.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_stay_bare() {
        for w in [
            "nix-env",
            "/nix/store/abc-nixos-system-x-26.05/bin/switch-to-configuration",
            "--on-active=90s",
            "root@vgnixmini",
            "a,b+c:d",
        ] {
            assert_eq!(quote(w).unwrap(), w);
        }
    }

    #[test]
    fn specials_are_single_quoted() {
        assert_eq!(quote("").unwrap(), "''");
        assert_eq!(quote("a b").unwrap(), "'a b'");
        assert_eq!(quote("=cmd").unwrap(), "'=cmd'");
        assert_eq!(quote("~root").unwrap(), "'~root'");
        assert_eq!(quote("%self").unwrap(), "'%self'");
        assert_eq!(quote("it's").unwrap(), r"'it'\''s'");
        assert_eq!(quote("'").unwrap(), r"''\'''");
    }

    #[test]
    fn refuses_nul_and_backslash() {
        assert!(matches!(quote("a\0b"), Err(QuoteError::Nul(_))));
        assert!(matches!(quote(r"a\b"), Err(QuoteError::Backslash(_))));
        assert!(join(&["ok", r"\"]).is_err());
    }

    /// Adversarial inputs: everything a shell might expand, split, glob or
    /// execute. Each must quote to a single-quoted word with no unquoted
    /// metacharacter outside the quotes.
    const ADVERSARIAL: &[&str] = &[
        "$(reboot)",
        "`reboot`",
        "; reboot",
        "&& reboot",
        "| reboot",
        "a\nreboot",
        "$HOME",
        "${IFS}",
        "*",
        "?",
        "[a-z]",
        "{a,b}",
        "!!",
        "#comment",
        "-o ProxyCommand=reboot",
        "'; reboot; '",
        "''",
        "\"",
        "a\tb",
        "> /etc/passwd",
        "<(reboot)",
        "%1",
        "ünïcödé",
    ];

    #[test]
    fn adversarial_inputs_round_trip() {
        for input in ADVERSARIAL {
            let q = quote(input).unwrap();
            assert!(q.starts_with('\'') && q.ends_with('\''), "{input:?} → {q}");
            assert_eq!(posix_unquote(&q), *input, "{q}");
        }
        let argv = ["echo", "$(x)", "it's", "", "a b"];
        let joined = join(&argv).unwrap();
        assert_eq!(joined, r"echo '$(x)' 'it'\''s' '' 'a b'");
        assert_eq!(posix_split(&joined), argv);
    }

    /// Reverse of POSIX quoting for the subset `quote` emits: bare words,
    /// '…' spans, and `\'`. Panics on anything else, so a regression that
    /// emits other syntax fails loudly.
    fn posix_unquote(word: &str) -> String {
        let mut out = String::new();
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => {
                    for c in chars.by_ref() {
                        if c == '\'' {
                            break;
                        }
                        out.push(c);
                    }
                }
                '\\' => out.push(chars.next().expect("dangling backslash")),
                c if is_bare(c) || c == '=' => out.push(c),
                c => panic!("unquoted metacharacter {c:?} in {word:?}"),
            }
        }
        out
    }

    fn posix_split(line: &str) -> Vec<String> {
        // Words are separated by single spaces outside quotes.
        let mut words = Vec::new();
        let mut cur = String::new();
        let mut in_quote = false;
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' if !in_quote => {
                    cur.push(c);
                    cur.extend(chars.next());
                }
                '\'' => {
                    in_quote = !in_quote;
                    cur.push(c);
                }
                ' ' if !in_quote => words.push(posix_unquote(&std::mem::take(&mut cur))),
                c => cur.push(c),
            }
        }
        words.push(posix_unquote(&cur));
        words
    }
}
