//! Comment and string removal, and the string literals found on the way.

use crate::model::Language;

#[derive(Debug, Clone)]
pub struct StringLiteral {
    pub line: usize,
    pub value: String,
}

/// Sanitizes source code by replacing comments and string literal bodies with spaces
/// (preserving newlines and structural tokens), while capturing all string literals
/// with their line numbers for deterministic SQL, route, and env-var inspection.
pub fn sanitize_and_extract_strings(src: &str, lang: Language) -> (String, Vec<StringLiteral>) {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut clean = String::with_capacity(len);
    let mut strings = Vec::new();

    let mut i = 0;
    let mut line = 1usize;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            clean.push('\n');
            line += 1;
            i += 1;
            continue;
        }

        // Line comments: // (Rust, TS, JS, Go)
        if matches!(
            lang,
            Language::Rust | Language::TypeScript | Language::JavaScript | Language::Go
        ) && b == b'/'
            && i + 1 < len
            && bytes[i + 1] == b'/'
        {
            while i < len && bytes[i] != b'\n' {
                clean.push(' ');
                i += 1;
            }
            continue;
        }

        // Block comments: /* ... */
        if matches!(
            lang,
            Language::Rust
                | Language::TypeScript
                | Language::JavaScript
                | Language::Go
                | Language::Sql
        ) && b == b'/'
            && i + 1 < len
            && bytes[i + 1] == b'*'
        {
            clean.push(' ');
            clean.push(' ');
            i += 2;
            let mut depth = 1usize;
            while i < len {
                if bytes[i] == b'\n' {
                    clean.push('\n');
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    clean.push(' ');
                    clean.push(' ');
                    i += 2;
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                } else if lang == Language::Rust
                    && bytes[i] == b'/'
                    && i + 1 < len
                    && bytes[i + 1] == b'*'
                {
                    // Rust block comments nest.
                    clean.push(' ');
                    clean.push(' ');
                    i += 2;
                    depth += 1;
                } else {
                    clean.push(' ');
                    i += 1;
                }
            }
            continue;
        }

        // Python comments: #
        if lang == Language::Python && b == b'#' {
            while i < len && bytes[i] != b'\n' {
                clean.push(' ');
                i += 1;
            }
            continue;
        }

        // SQL line comments: --
        if lang == Language::Sql && b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            while i < len && bytes[i] != b'\n' {
                clean.push(' ');
                i += 1;
            }
            continue;
        }

        // Python triple-quoted strings """ or '''
        if lang == Language::Python
            && (b == b'"' || b == b'\'')
            && i + 2 < len
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let quote = b;
            let start_line = line;
            clean.push('"');
            clean.push('"');
            clean.push(' ');
            i += 3;
            let mut val = String::new();
            while i < len {
                if bytes[i] == b'\n' {
                    clean.push('\n');
                    val.push('\n');
                    line += 1;
                    i += 1;
                } else if bytes[i] == quote
                    && i + 2 < len
                    && bytes[i + 1] == quote
                    && bytes[i + 2] == quote
                {
                    clean.push(' ');
                    clean.push(' ');
                    clean.push(' ');
                    i += 3;
                    break;
                } else if let Some(ch) = src[i..].chars().next() {
                    val.push(ch);
                    clean.push(' ');
                    i += ch.len_utf8();
                } else {
                    i += 1;
                }
            }
            strings.push(StringLiteral {
                line: start_line,
                value: val,
            });
            continue;
        }

        // Rust raw strings r#"..."# or r"..."
        if lang == Language::Rust
            && b == b'r'
            && i + 1 < len
            && (bytes[i + 1] == b'"' || bytes[i + 1] == b'#')
        {
            let mut hashes = 0usize;
            let mut j = i + 1;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let start_line = line;
                clean.push('"');
                i = j + 1;
                let mut val = String::new();
                while i < len {
                    if bytes[i] == b'\n' {
                        clean.push('\n');
                        val.push('\n');
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'"' {
                        let mut k = 0usize;
                        while k < hashes && i + 1 + k < len && bytes[i + 1 + k] == b'#' {
                            k += 1;
                        }
                        if k == hashes {
                            clean.push('"');
                            i += 1 + hashes;
                            break;
                        } else {
                            val.push('"');
                            clean.push(' ');
                            i += 1;
                        }
                    } else if let Some(ch) = src[i..].chars().next() {
                        val.push(ch);
                        clean.push(' ');
                        i += ch.len_utf8();
                    } else {
                        i += 1;
                    }
                }
                strings.push(StringLiteral {
                    line: start_line,
                    value: val,
                });
                continue;
            }
        }

        // Standard quoted strings: "...", '...', `...`
        if b == b'"' || b == b'\'' || b == b'`' {
            if lang == Language::Rust && b == b'\'' && !is_char_literal(&src[i + 1..]) {
                // A lifetime (`'a`, `'_`, `'static`), not the start of a literal.
                clean.push('\'');
                i += 1;
                continue;
            }
            // `Don't` in the text of a JSX element: no string begins inside a word.
            if matches!(lang, Language::TypeScript | Language::JavaScript)
                && b == b'\''
                && bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric)
                && is_inside_word(&bytes[..i])
            {
                clean.push(' ');
                i += 1;
                continue;
            }
            // Quoted SQL names are identifiers: their text must survive.
            if lang == Language::Sql && b != b'\'' {
                clean.push(b as char);
                i += 1;
                while i < len && bytes[i] != b'\n' {
                    let Some(ch) = src[i..].chars().next() else {
                        break;
                    };
                    clean.push(ch);
                    i += ch.len_utf8();
                    if ch == b as char {
                        break;
                    }
                }
                continue;
            }
            // Template literals, Go raw strings and Rust strings may span lines.
            let multiline = b == b'`' || (lang == Language::Rust && b == b'"');
            let quote = b;
            let start_line = line;
            clean.push('"');
            i += 1;
            let mut val = String::new();
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    // Skip the escaped char as a whole char (it may be multi-byte) and keep
                    // escaped newlines so later line numbers stay aligned with the source.
                    clean.push(' ');
                    i += 1;
                    if bytes[i] == b'\r' && i + 1 < len && bytes[i + 1] == b'\n' {
                        clean.push(' ');
                        i += 1;
                    }
                    if bytes[i] == b'\n' {
                        clean.push('\n');
                        line += 1;
                        i += 1;
                    } else if let Some(ch) = src[i..].chars().next() {
                        clean.push(' ');
                        i += ch.len_utf8();
                    }
                    continue;
                }
                if bytes[i] == b'\n' {
                    clean.push('\n');
                    val.push('\n');
                    line += 1;
                    i += 1;
                    if !multiline {
                        break;
                    }
                } else if bytes[i] == quote {
                    clean.push('"');
                    i += 1;
                    break;
                } else if let Some(ch) = src[i..].chars().next() {
                    val.push(ch);
                    clean.push(' ');
                    i += ch.len_utf8();
                } else {
                    i += 1;
                }
            }
            if !val.is_empty() {
                strings.push(StringLiteral {
                    line: start_line,
                    value: val,
                });
            }
            continue;
        }

        if let Some(ch) = src[i..].chars().next() {
            clean.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }

    (clean, strings)
}

/// Decides what a `'` opens in Rust. A character literal is one character or one escape
/// followed by a closing quote; anything else is a lifetime.
fn is_char_literal(after_quote: &str) -> bool {
    let mut chars = after_quote.chars();
    match chars.next() {
        Some('\\') => true,
        Some('\n') | None => false,
        Some(_) => chars.next() == Some('\''),
    }
}

/// True when a quote after `before` follows a letter that is not the end of a keyword: in
/// minified code `return'a'` and `case'a'` are strings.
fn is_inside_word(before: &[u8]) -> bool {
    let letters = before
        .iter()
        .rev()
        .take(16)
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
        .count();
    let word = &before[before.len() - letters..];
    letters > 0
        && !matches!(
            word,
            b"return"
                | b"case"
                | b"typeof"
                | b"in"
                | b"of"
                | b"from"
                | b"import"
                | b"export"
                | b"else"
                | b"do"
                | b"void"
                | b"delete"
                | b"throw"
                | b"default"
                | b"extends"
                | b"yield"
                | b"await"
                | b"instanceof"
                | b"as"
        )
}

/// The literals that start on `line_no`. Literals are stored in line order.
pub fn strings_on(strings: &[StringLiteral], line_no: usize) -> &[StringLiteral] {
    let from = strings.partition_point(|s| s.line < line_no);
    let to = from + strings[from..].partition_point(|s| s.line == line_no);
    &strings[from..to]
}
