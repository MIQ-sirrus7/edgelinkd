use serde_json::Error;

pub(super) fn message(input: &str, error: &Error) -> String {
    let description = error.to_string();
    let reason = description.rsplit_once(" at line ").map_or(description.as_str(), |(reason, _)| reason);
    let line_start: usize = input.split_inclusive('\n').take(error.line().saturating_sub(1)).map(str::len).sum();
    let mut byte =
        if error.is_eof() { input.len() } else { (line_start + error.column().saturating_sub(1)).min(input.len()) };
    while !input.is_char_boundary(byte) {
        byte -= 1;
    }
    let before = &input[..byte];
    let position = before.encode_utf16().count();
    let last = before.trim_end_matches([' ', '\t', '\r', '\n']).chars().next_back();
    let token = input[byte..].chars().next();
    let number = before.rsplit(['[', '{', ':', ',', ' ', '\r', '\n', '\t']).next().unwrap_or("");
    let numeric = number.starts_with(|c: char| c == '-' || c.is_ascii_digit());
    let detail = match reason {
        "invalid number" | "EOF while parsing a value" if numeric && number.ends_with('.') => {
            "Unterminated fractional number"
        }
        "invalid number" | "EOF while parsing a value"
            if numeric && number.ends_with(['e', 'E', '+', '-']) && number != "-" =>
        {
            "Exponent part is missing a number"
        }
        "invalid number" | "EOF while parsing a value" if number == "-" => "No number after minus sign",
        "invalid number" if token.is_some_and(|ch| ch.is_ascii_digit()) => "Unexpected number",
        "EOF while parsing a value" if last == Some(',') && expecting_key(before) => {
            "Expected double-quoted property name"
        }
        "EOF while parsing an object" if last == Some('"') && expecting_key(before) => {
            "Expected ':' after property name"
        }
        "EOF while parsing a value" => return "Unexpected end of JSON input".into(),
        "EOF while parsing a string" if before.ends_with('\\') => return "Unexpected end of JSON input".into(),
        "EOF while parsing a string" => "Unterminated string",
        "EOF while parsing a list" if matches!(last, Some('[' | ',')) => return "Unexpected end of JSON input".into(),
        "EOF while parsing a list" | "expected `,` or `]`" => "Expected ',' or ']' after array element",
        "EOF while parsing an object" | "key must be a string" if last == Some('{') => "Expected property name or '}'",
        "EOF while parsing an object" | "key must be a string" if last == Some(',') => {
            "Expected double-quoted property name"
        }
        "EOF while parsing an object" | "expected `,` or `}`" => "Expected ',' or '}' after property value",
        "expected `:`" => "Expected ':' after property name",
        "trailing comma" if token == Some('}') => "Expected double-quoted property name",
        "expected ident" | "expected value" | "trailing comma" => return unexpected(input, position, token),
        "trailing characters" => "Unexpected non-whitespace character after JSON",
        "control character (\\u0000-\\u001F) found while parsing a string" => "Bad control character in string literal",
        "invalid escape" => "Bad escaped character",
        _ => return format!("JSON parse error: {error}"),
    };

    let mut line = 1;
    let mut column = 1;
    let mut previous_cr = false;
    for ch in before.chars() {
        if ch == '\r' || ch == '\n' {
            if ch == '\r' || !previous_cr {
                line += 1;
            }
            column = 1;
        } else {
            column += ch.len_utf16();
        }
        previous_cr = ch == '\r';
    }
    let qualifier = if reason == "trailing characters" { "" } else { " in JSON" };
    format!("{detail}{qualifier} at position {position} (line {line} column {column})")
}

// serde reports the same EOF for unfinished array elements and object keys.
// Track the enclosing container and the token preceding the last string.
fn expecting_key(prefix: &str) -> bool {
    let mut containers = Vec::new();
    let mut bytes = prefix.bytes();
    let mut previous = None;
    let mut key = false;
    while let Some(ch) = bytes.next() {
        match ch {
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            b'{' | b'[' => containers.push(ch),
            b'}' | b']' => {
                containers.pop();
            }
            b'"' => {
                key = containers.last() == Some(&b'{') && matches!(previous, Some(b'{' | b','));
                while let Some(c) = bytes.next() {
                    match c {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b',' => key = containers.last() == Some(&b'{'),
            _ => {}
        }
        previous = Some(ch);
    }
    key
}

fn unexpected(input: &str, position: usize, token: Option<char>) -> String {
    let Some(token) = token else { return "Unexpected end of JSON input".into() };
    if matches!(input, "undefined" | "NaN" | "Infinity" | "[object Object]") {
        return format!("\"{input}\" is not valid JSON");
    }
    let length = input.encode_utf16().count();
    let (start, end) =
        if length <= 20 { (0, length) } else { (position.saturating_sub(10), length.min(position + 10)) };
    let units: Vec<_> = input.encode_utf16().skip(start).take(end - start).collect();
    let snippet = String::from_utf16_lossy(&units);
    let left = if start > 0 { "..." } else { "" };
    let right = if end < length { "..." } else { "" };
    format!("Unexpected token '{token}', {left}\"{snippet}\"{right} is not valid JSON")
}
