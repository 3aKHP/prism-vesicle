//! Display-only Markdown & LaTeX preprocessing.
//!
//! Transformations here are strictly presentation-only and never mutate stored
//! session records, provider messages, or artifact files. Fenced code blocks
//! and inline code spans are protected verbatim before LaTeX math and Markdown
//! formatting extensions run.

fn greek_command(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        _ => return None,
    })
}

fn symbol_command(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "sim" => "∼",
        "equiv" => "≡",
        "infty" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "partial" => "∂",
        "nabla" => "∇",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "superset" => "⊃",
        "supseteq" => "⊇",
        "emptyset" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "neg" => "¬",
        "land" => "∧",
        "lor" => "∨",
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "degree" => "°",
        _ => return None,
    })
}

fn is_strip_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "left"
            | "right"
            | "big"
            | "Big"
            | "bigg"
            | "Bigg"
            | "mathrm"
            | "mathit"
            | "mathbf"
            | "text"
    )
}

fn superscript_char(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'n' => 'ⁿ',
        'i' => 'ⁱ',
        _ => return None,
    })
}

fn subscript_char(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        _ => return None,
    })
}

fn emoji_shortcode(name: &str) -> Option<&'static str> {
    Some(match name {
        "smile" => "😄",
        "rocket" => "🚀",
        "warning" => "⚠️",
        "fire" => "🔥",
        "crystal_ball" => "🔮",
        "+1" => "👍",
        "-1" => "👎",
        "shipit" => "🚢",
        _ => return None,
    })
}

/// True when the byte immediately before `byte_index` is an unescaped backslash.
pub(super) fn is_unescaped_backslash_before(input: &str, byte_index: usize) -> bool {
    let bytes = input.as_bytes();
    let mut count = 0usize;
    let mut cursor = byte_index;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        count += 1;
        cursor -= 1;
    }
    count % 2 == 1
}

/// Length of the backslash run ending at `byte_index` (inclusive).
fn backslash_run_ending_at(input: &str, byte_index: usize) -> usize {
    let bytes = input.as_bytes();
    let mut run = 0usize;
    let mut cursor = byte_index + 1;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        run += 1;
        cursor -= 1;
    }
    run
}

pub fn prepare_markdown_for_display(content: &str) -> String {
    let mut output = String::with_capacity(content.len());
    let mut buffer = String::new();
    let mut fenced = false;

    for full_line in content.split_inclusive('\n') {
        let trimmed = full_line.trim_start();
        if trimmed.starts_with("```") {
            if !buffer.is_empty() {
                if fenced {
                    output.push_str(&buffer);
                } else {
                    output.push_str(&transform_outside_fences(&buffer));
                }
                buffer.clear();
            }
            fenced = !fenced;
            output.push_str(full_line);
        } else {
            buffer.push_str(full_line);
        }
    }

    if !buffer.is_empty() {
        if fenced {
            output.push_str(&buffer);
        } else {
            output.push_str(&transform_outside_fences(&buffer));
        }
    }

    output
}

fn transform_outside_fences(input: &str) -> String {
    let (protected, spans) = protect_inline_code_spans(input);
    let math = render_latex_math(&protected);
    let formatted = render_markdown_formatting_extensions(&math);
    restore_inline_code_spans(&formatted, &spans)
}

const CODE_SENTINEL_OPEN: char = '\u{e000}';
const CODE_SENTINEL_CLOSE: char = '\u{e001}';

fn protect_inline_code_spans(input: &str) -> (String, Vec<String>) {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut spans = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'`' && !is_unescaped_backslash_before(input, i) {
            let mut ticks = 0;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let content_start = i + ticks;
            let mut search = content_start;
            let mut close_at = None;
            while search < bytes.len() {
                if bytes[search] == b'`' {
                    let mut run = 0;
                    while search + run < bytes.len() && bytes[search + run] == b'`' {
                        run += 1;
                    }
                    if run == ticks {
                        close_at = Some(search + run);
                        break;
                    }
                    search += run;
                } else {
                    search += 1;
                }
            }
            if let Some(end) = close_at {
                let idx = spans.len();
                spans.push(input[i..end].to_owned());
                out.push(CODE_SENTINEL_OPEN);
                out.push_str(&idx.to_string());
                out.push(CODE_SENTINEL_CLOSE);
                i = end;
            } else {
                // CommonMark §6.1: an unmatched backtick string is literal and
                // must not be re-split into shorter runs.
                out.push_str(&input[i..i + ticks]);
                i += ticks;
            }
            continue;
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, spans)
}

fn restore_inline_code_spans(input: &str, spans: &[String]) -> String {
    if spans.is_empty() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find(CODE_SENTINEL_OPEN) {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + CODE_SENTINEL_OPEN.len_utf8()..];
        let Some(close) = after_open.find(CODE_SENTINEL_CLOSE) else {
            out.push(CODE_SENTINEL_OPEN);
            rest = after_open;
            break;
        };
        let key = &after_open[..close];
        if let Ok(idx) = key.parse::<usize>()
            && let Some(original) = spans.get(idx)
        {
            out.push_str(original);
        } else {
            out.push(CODE_SENTINEL_OPEN);
            out.push_str(key);
            out.push(CODE_SENTINEL_CLOSE);
        }
        rest = &after_open[close + CODE_SENTINEL_CLOSE.len_utf8()..];
    }
    out.push_str(rest);
    out
}

pub(super) fn render_latex_math(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut index = 0;

    while index < input.len() {
        let rest = &input[index..];

        if rest.starts_with("$$")
            && let Some(end) = find_unescaped(input, "$$", index + 2)
        {
            if is_unescaped_backslash_before(input, index) {
                output.push_str(&input[index..end + 2]);
            } else {
                output.push_str(&render_display_math(&input[index + 2..end]));
            }
            index = end + 2;
            continue;
        }

        if rest.starts_with("\\[")
            && backslash_run_ending_at(input, index) == 1
            && let Some(end) = find_unescaped(input, "\\]", index + 2)
            && has_formula_signal(&input[index + 2..end])
        {
            output.push_str(&render_display_math(&input[index + 2..end]));
            index = end + 2;
            continue;
        }

        if rest.starts_with("\\(")
            && backslash_run_ending_at(input, index) == 1
            && let Some(end) = find_unescaped(input, "\\)", index + 2)
            && has_formula_signal(&input[index + 2..end])
        {
            output.push_str(&render_formula(&input[index + 2..end]));
            index = end + 2;
            continue;
        }

        if rest.starts_with('$')
            && !rest.starts_with("$$")
            && !is_unescaped_backslash_before(input, index)
            && let Some(end) = find_inline_dollar_close(input, index + 1)
        {
            let formula = &input[index + 1..end];
            if is_likely_inline_math(formula) {
                output.push_str(&render_formula(formula));
                index = end + 1;
                continue;
            }
        }

        let ch = rest.chars().next().expect("valid utf-8 boundary");
        output.push(ch);
        index += ch.len_utf8();
    }

    output
}

fn render_display_math(formula: &str) -> String {
    format!("⟦ {} ⟧", render_formula(formula))
}

fn render_formula(formula: &str) -> String {
    let mut rendered = formula.trim().to_owned();
    rendered = replace_latex_binary_command(&rendered, "frac", |num, den| {
        format!("({})/({})", render_formula(num), render_formula(den))
    });
    rendered = replace_latex_unary_command(&rendered, "sqrt", |val| {
        format!("√({})", render_formula(val))
    });
    rendered = replace_latex_commands(&rendered);
    rendered = collapse_spaces(&rendered);
    rendered = replace_latex_scripts(&rendered);
    compact_formula_operators(&rendered)
}

fn replace_latex_binary_command<F>(input: &str, command: &str, replacement: F) -> String
where
    F: Fn(&str, &str) -> String,
{
    let marker = format!("\\{command}");
    let mut output = String::with_capacity(input.len());
    let mut index = 0;

    while index < input.len() {
        let Some(rel) = input[index..].find(&marker) else {
            output.push_str(&input[index..]);
            break;
        };
        let start = index + rel;
        let after_marker = start + marker.len();
        if let Some((first_val, first_end)) = read_brace_group(input, after_marker)
            && let Some((second_val, second_end)) = read_brace_group(input, first_end)
        {
            output.push_str(&input[index..start]);
            output.push_str(&replacement(first_val, second_val));
            index = second_end;
        } else {
            output.push_str(&input[index..after_marker]);
            index = after_marker;
        }
    }

    output
}

fn replace_latex_unary_command<F>(input: &str, command: &str, replacement: F) -> String
where
    F: Fn(&str) -> String,
{
    let marker = format!("\\{command}");
    let mut output = String::with_capacity(input.len());
    let mut index = 0;

    while index < input.len() {
        let Some(rel) = input[index..].find(&marker) else {
            output.push_str(&input[index..]);
            break;
        };
        let start = index + rel;
        let after_marker = start + marker.len();
        if let Some((val, end)) = read_brace_group(input, after_marker) {
            output.push_str(&input[index..start]);
            output.push_str(&replacement(val));
            index = end;
        } else {
            output.push_str(&input[index..after_marker]);
            index = after_marker;
        }
    }

    output
}

fn read_brace_group(input: &str, start: usize) -> Option<(&str, usize)> {
    let mut index = start;
    while index < input.len() {
        let ch = input[index..].chars().next()?;
        if ch.is_whitespace() {
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    if !input[index..].starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let value_start = index + 1;
    let bytes = input.as_bytes();
    while index < bytes.len() {
        if bytes[index] == b'{' && !is_unescaped_backslash_before(input, index) {
            depth += 1;
        } else if bytes[index] == b'}' && !is_unescaped_backslash_before(input, index) {
            depth -= 1;
            if depth == 0 {
                return Some((&input[value_start..index], index + 1));
            }
        }
        index += 1;
    }
    None
}

fn replace_latex_commands(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if matches!(next, b',' | b';' | b':' | b'!') {
                out.push(' ');
                i += 2;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                continue;
            }
            if matches!(next, b'{' | b'}' | b'$') {
                out.push(next as char);
                i += 2;
                continue;
            }
            if next.is_ascii_alphabetic() {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
                    end += 1;
                }
                let cmd = &input[start..end];
                if let Some(sym) = greek_command(cmd).or_else(|| symbol_command(cmd)) {
                    out.push_str(sym);
                } else if !is_strip_command(cmd) {
                    out.push_str(cmd);
                }
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn collapse_spaces(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_owned()
}

fn replace_latex_scripts(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if (bytes[i] == b'^' || bytes[i] == b'_') && i + 1 < bytes.len() {
            let is_super = bytes[i] == b'^';
            if bytes[i + 1] == b'{' {
                let start = i + 2;
                if let Some(close_rel) = input[start..].find('}') {
                    let inner = &input[start..start + close_rel];
                    let char_count = inner.chars().count();
                    if (1..=16).contains(&char_count)
                        && !inner.contains('{')
                        && !inner.contains('\n')
                    {
                        out.push_str(&map_script(inner, is_super));
                        i = start + close_rel + 1;
                        continue;
                    }
                }
            } else {
                let next_ch = input[i + 1..].chars().next().expect("valid utf-8 boundary");
                if is_script_atom(next_ch) {
                    out.push_str(&map_script(&next_ch.to_string(), is_super));
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn compact_formula_operators(input: &str) -> String {
    const OPS: &[char] = &['=', '+', '-', '×', '·', '/', '<', '>', '≤', '≥', '≈', '≠'];
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if OPS.contains(&ch) {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push(ch);
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            continue;
        }
        if ch == ',' {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push_str(", ");
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }

    out.trim().to_owned()
}

fn is_script_atom(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '=' | '(' | ')')
}

fn map_script(value: &str, superscript: bool) -> String {
    value
        .chars()
        .map(|ch| {
            let mapped = if superscript {
                superscript_char(ch)
            } else {
                subscript_char(ch)
            };
            mapped.unwrap_or(ch)
        })
        .collect()
}

fn has_formula_signal(formula: &str) -> bool {
    let mut prev_alpha = false;
    let mut prev_digit = false;
    for ch in formula.chars() {
        if matches!(
            ch,
            '\\' | '^' | '_' | '=' | '+' | '-' | '*' | '/' | '<' | '>'
        ) {
            return true;
        }
        let is_alpha = ch.is_ascii_alphabetic();
        let is_digit = ch.is_ascii_digit();
        if (prev_alpha && is_digit) || (prev_digit && is_alpha) {
            return true;
        }
        prev_alpha = is_alpha;
        prev_digit = is_digit;
    }
    false
}

fn is_likely_inline_math(formula: &str) -> bool {
    !formula.is_empty()
        && formula.len() <= 160
        && formula.trim() == formula
        && !formula.contains('\n')
        && has_formula_signal(formula)
}

fn find_inline_dollar_close(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return None;
        }
        if bytes[i] == b'$'
            && !is_unescaped_backslash_before(input, i)
            && !input[i..].starts_with("$$")
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_unescaped(input: &str, needle: &str, start: usize) -> Option<usize> {
    let mut pos = start;
    while let Some(rel) = input[pos..].find(needle) {
        let abs = pos + rel;
        if !is_unescaped_backslash_before(input, abs) {
            return Some(abs);
        }
        pos = abs + needle.len();
    }
    None
}

fn render_markdown_formatting_extensions(input: &str) -> String {
    let s = render_highlight_marks(input);
    let s = render_images(&s);
    let s = render_html_fallbacks(&s);
    let s = render_native_scripts(&s);
    let s = render_footnotes(&s);
    let s = render_definition_lists(&s);
    render_emoji_shortcodes(&s)
}

fn render_highlight_marks(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if input[i..].starts_with("==")
            && (i == 0 || bytes[i - 1] != b'=')
            && !is_unescaped_backslash_before(input, i)
        {
            let inner_start = i + 2;
            if inner_start < bytes.len()
                && bytes[inner_start] != b'='
                && bytes[inner_start] != b'\n'
            {
                let mut j = inner_start;
                let mut found = None;
                while j + 1 < bytes.len() {
                    if bytes[j] == b'\n' {
                        break;
                    }
                    if bytes[j] == b'=' && bytes[j + 1] == b'=' {
                        if (j + 2 >= bytes.len() || bytes[j + 2] != b'=')
                            && !is_unescaped_backslash_before(input, j)
                        {
                            found = Some(j);
                        }
                        break;
                    }
                    j += 1;
                }
                if let Some(close) = found {
                    out.push_str("▰ ");
                    out.push_str(input[inner_start..close].trim());
                    out.push_str(" ▰");
                    i = close + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn render_images(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if input[i..].starts_with("![") && !is_unescaped_backslash_before(input, i) {
            let label_start = i + 2;
            if let Some(bracket_rel) = input[label_start..].find(']') {
                let bracket = label_start + bracket_rel;
                if !is_unescaped_backslash_before(input, bracket)
                    && input[bracket + 1..].starts_with('(')
                    && let Some(paren_rel) = input[bracket + 2..].find(')')
                {
                    let paren = bracket + 2 + paren_rel;
                    let payload = &input[bracket + 2..paren];
                    if !payload.contains(['\n', '\r'])
                        && !payload.is_empty()
                        && !payload.starts_with(char::is_whitespace)
                    {
                        let url_end = payload.find(char::is_whitespace).unwrap_or(payload.len());
                        let url = &payload[..url_end];
                        let tail = &payload[url_end..];
                        let valid_tail = tail.is_empty() || {
                            let trimmed = tail.trim_start();
                            trimmed
                                .strip_prefix('"')
                                .and_then(|rest| rest.strip_suffix('"'))
                                .is_some_and(|title| !title.contains('"'))
                        };
                        if !url.is_empty() && valid_tail {
                            let label = input[label_start..bracket].trim();
                            let alt = if label.is_empty() { "image" } else { label };
                            out.push_str(&format!("🖼 {alt} ({url})"));
                            i = paren + 1;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn render_html_fallbacks(input: &str) -> String {
    let mut s = replace_details_blocks(input);
    s = replace_abbr_tags(&s);
    s = replace_paired_html_tag(&s, "kbd", |v| format!("‹{}›", strip_known_html(v).trim()));
    s = replace_paired_html_tag(&s, "mark", |v| {
        format!("▰ {} ▰", strip_known_html(v).trim())
    });
    s = replace_paired_html_tag(&s, "u", |v| format!("＿{}＿", strip_known_html(v).trim()));
    s = replace_br_and_block_tags(&s);
    s
}

fn find_tag_ci(haystack: &str, needle_lower: &str, from: usize) -> Option<usize> {
    let lower = haystack[from..].to_ascii_lowercase();
    lower.find(needle_lower).map(|rel| from + rel)
}

fn replace_details_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while let Some(open) = find_tag_ci(input, "<details>", i) {
        if is_unescaped_backslash_before(input, open) {
            out.push_str(&input[i..open + 9]);
            i = open + 9;
            continue;
        }
        let Some(close) = find_tag_ci(input, "</details>", open + 9) else {
            break;
        };
        let inner = &input[open + 9..close];
        if let Some(sum_open) = find_tag_ci(inner, "<summary>", 0)
            && inner[..sum_open].trim().is_empty()
            && let Some(sum_close) = find_tag_ci(inner, "</summary>", sum_open + 9)
        {
            out.push_str(&input[i..open]);
            let title = strip_known_html(&inner[sum_open + 9..sum_close])
                .trim()
                .to_owned();
            let body = strip_known_html(&inner[sum_close + 10..]).trim().to_owned();
            if body.is_empty() {
                out.push_str(&format!("▸ {title}"));
            } else {
                out.push_str(&format!("▸ {title}\n{body}"));
            }
            i = close + 10;
        } else {
            out.push_str(&input[i..open + 9]);
            i = open + 9;
        }
    }
    out.push_str(&input[i..]);
    out
}

fn replace_abbr_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while let Some(open) = find_tag_ci(input, "<abbr ", i) {
        if is_unescaped_backslash_before(input, open) {
            out.push_str(&input[i..open + 6]);
            i = open + 6;
            continue;
        }
        let Some(gt_rel) = input[open..].find('>') else {
            break;
        };
        let gt = open + gt_rel;
        let header = &input[open..gt];
        let header_lower = header.to_ascii_lowercase();
        let Some(title_pos) = header_lower.find("title=") else {
            out.push_str(&input[i..gt + 1]);
            i = gt + 1;
            continue;
        };
        let after_eq = &header[title_pos + 6..];
        let quote = after_eq.as_bytes().first().copied();
        if !matches!(quote, Some(b'"' | b'\'')) {
            out.push_str(&input[i..gt + 1]);
            i = gt + 1;
            continue;
        }
        let quote_char = quote.unwrap() as char;
        let Some(end_quote) = after_eq[1..].find(quote_char) else {
            out.push_str(&input[i..gt + 1]);
            i = gt + 1;
            continue;
        };
        let title = after_eq[1..1 + end_quote].trim();
        let Some(close) = find_tag_ci(input, "</abbr>", gt + 1) else {
            break;
        };
        let label = strip_known_html(&input[gt + 1..close]).trim().to_owned();
        out.push_str(&input[i..open]);
        out.push_str(&format!("{label} ({title})"));
        i = close + 7;
    }
    out.push_str(&input[i..]);
    out
}

fn replace_paired_html_tag<F>(input: &str, tag: &str, render: F) -> String
where
    F: Fn(&str) -> String,
{
    let open_pat = format!("<{tag}>");
    let close_pat = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while let Some(open) = find_tag_ci(input, &open_pat, i) {
        if is_unescaped_backslash_before(input, open) {
            out.push_str(&input[i..open + open_pat.len()]);
            i = open + open_pat.len();
            continue;
        }
        let Some(close) = find_tag_ci(input, &close_pat, open + open_pat.len()) else {
            break;
        };
        out.push_str(&input[i..open]);
        out.push_str(&render(&input[open + open_pat.len()..close]));
        i = close + close_pat.len();
    }
    out.push_str(&input[i..]);
    out
}

fn replace_br_and_block_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();

    while i < bytes.len() {
        if bytes[i] == b'<'
            && !is_unescaped_backslash_before(input, i)
            && let Some(gt_rel) = input[i..].find('>')
        {
            let tag_str = &input[i..=i + gt_rel];
            let inner = tag_str[1..tag_str.len() - 1].trim().to_ascii_lowercase();
            if inner == "br" || inner == "br/" || inner == "br /" {
                out.push('\n');
                i += gt_rel + 1;
                continue;
            }
            if inner == "/p" {
                // Collapse `</p>\s*<p...>` into a single newline.
                let after = i + gt_rel + 1;
                let ws_end = after
                    + input[after..]
                        .bytes()
                        .take_while(|b| b.is_ascii_whitespace())
                        .count();
                if input[ws_end..].starts_with('<')
                    && let Some(next_gt) = input[ws_end..].find('>')
                {
                    let next_inner = input[ws_end + 1..ws_end + next_gt]
                        .trim()
                        .to_ascii_lowercase();
                    if next_inner == "p" || next_inner.starts_with("p ") {
                        out.push('\n');
                        i = ws_end + next_gt + 1;
                        continue;
                    }
                }
                i = after;
                continue;
            }
            if matches!(inner.as_str(), "p" | "div" | "/div")
                || inner.starts_with("p ")
                || inner.starts_with("div ")
            {
                i += gt_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn strip_known_html(input: &str) -> String {
    const KNOWN: &[&str] = &[
        "div", "p", "span", "summary", "details", "mark", "u", "kbd", "abbr",
    ];
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(gt_rel) = input[i..].find('>')
        {
            let inner = input[i + 1..i + gt_rel].trim().to_ascii_lowercase();
            if inner == "br" || inner == "br/" || inner == "br /" {
                out.push('\n');
                i += gt_rel + 1;
                continue;
            }
            let name = inner
                .trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or("");
            if KNOWN.contains(&name) {
                i += gt_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Apply eligible single-tilde subscript (`H~2~O` -> `H₂O`) and single-caret
/// superscript (`E=mc^2^` -> `E=mc²`) transforms BEFORE `pulldown-cmark`
/// parsing so strict double-tilde strikethrough never collides with subscripts.
fn render_native_scripts(input: &str) -> String {
    let subs = replace_delimited_script(input, b'~', false);
    replace_delimited_script(&subs, b'^', true)
}

fn replace_delimited_script(input: &str, delim: u8, superscript: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == delim
            && (i == 0 || bytes[i - 1] != delim)
            && !is_unescaped_backslash_before(input, i)
            && i + 1 < bytes.len()
            && bytes[i + 1] != delim
        {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && end - start < 8
                && is_script_atom(bytes[end] as char)
                && bytes[end].is_ascii()
            {
                end += 1;
            }
            if end > start
                && end < bytes.len()
                && bytes[end] == delim
                && (end + 1 >= bytes.len() || bytes[end + 1] != delim)
            {
                let value = &input[start..end];
                if value.len() == 1 || value.bytes().any(|b| b.is_ascii_digit()) {
                    out.push_str(&map_script(value, superscript));
                    i = end + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn render_footnotes(input: &str) -> String {
    let mut lines_out = Vec::new();
    for line in input.split('\n') {
        let stripped_cr = line.strip_suffix('\r').unwrap_or(line);
        let cr = if line.ends_with('\r') { "\r" } else { "" };
        if let Some(after_open) = stripped_cr.strip_prefix("[^")
            && let Some(close) = after_open.find("]:")
            && close > 0
            && !after_open[..close].contains(']')
        {
            let label = &after_open[..close];
            let body = after_open[close + 2..].trim_start();
            lines_out.push(format!("［{label}］ {body}{cr}"));
            continue;
        }
        lines_out.push(line.to_owned());
    }
    let joined = lines_out.join("\n");

    let mut out = String::with_capacity(joined.len());
    let mut i = 0;
    while i < joined.len() {
        if joined[i..].starts_with("[^")
            && !is_unescaped_backslash_before(&joined, i)
            && let Some(close_rel) = joined[i + 2..].find(']')
            && close_rel > 0
        {
            let label = &joined[i + 2..i + 2 + close_rel];
            if !label.contains('\n') {
                out.push_str(&format!("［{label}］"));
                i += 2 + close_rel + 1;
                continue;
            }
        }
        let ch = joined[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn render_definition_lists(input: &str) -> String {
    let mut output: Vec<String> = Vec::new();
    for raw_line in input.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(after_colon) = line.strip_prefix(':')
            && after_colon.starts_with(char::is_whitespace)
        {
            let value = after_colon.trim_start();
            if !value.is_empty() {
                if let Some(prev) = output.last_mut()
                    && !prev.trim().is_empty()
                    && !prev.trim_start().starts_with('→')
                    && !prev.contains(" — ")
                {
                    prev.push_str(" — ");
                    prev.push_str(value);
                } else {
                    output.push(format!("  → {value}"));
                }
                continue;
            }
        }
        output.push(line.to_owned());
    }
    output.join("\n")
}

fn render_emoji_shortcodes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b':' && !is_unescaped_backslash_before(input, i) {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'+' | b'-'))
            {
                end += 1;
            }
            if end > start
                && end < bytes.len()
                && bytes[end] == b':'
                && let Some(emoji) = emoji_shortcode(&input[start..end])
            {
                out.push_str(emoji);
                i = end + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}
