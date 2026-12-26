use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};

mod catalog;

pub use catalog::{ALL_MESSAGE_KEYS, MessageKey};

use catalog::{Template, template_for};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Locale {
    #[default]
    En = 0,
    ZhCn = 1,
}

pub const SUPPORTED_LOCALES: [Locale; 2] = [Locale::En, Locale::ZhCn];

static CURRENT_LOCALE: AtomicU8 = AtomicU8::new(Locale::En as u8);

impl Locale {
    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhCn => "简体中文",
        }
    }

    /// Normalize a raw locale tag (`_` -> `-`, strip `.codeset` and `@modifier`)
    /// and match supported locales (`en`/`en-*` -> `En`,
    /// `zh`/`zh-cn`/`zh-hans`/`zh-hans-*` -> `ZhCn`).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let without_modifier = trimmed.split('@').next().unwrap_or("");
        let base = without_modifier.split('.').next().unwrap_or("");
        let normalized = base.replace('_', "-").to_ascii_lowercase();
        if normalized == "en" || normalized.starts_with("en-") {
            return Some(Self::En);
        }
        if matches!(normalized.as_str(), "zh" | "zh-cn" | "zh-hans")
            || normalized.starts_with("zh-hans-")
            || normalized.starts_with("zh-cn-")
        {
            return Some(Self::ZhCn);
        }
        None
    }

    const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::ZhCn,
            _ => Self::En,
        }
    }
}

impl fmt::Display for Locale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

fn is_posix_c_locale(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let without_modifier = trimmed.split('@').next().unwrap_or("");
    let base = without_modifier.split('.').next().unwrap_or("");
    matches!(base.to_ascii_lowercase().as_str(), "c" | "posix")
}

/// Resolve the active locale following exact precedence:
/// `settings.yaml language` > `VESICLE_LANG` > `LC_ALL` > `LANG` > `Locale::En`.
/// Explicit POSIX `C`/`POSIX`/`C.UTF-8` overrides in environment variables resolve
/// immediately to `Locale::En` instead of falling through to lower-precedence vars.
pub fn resolve_locale(
    settings_language: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Locale {
    if let Some(locale) = settings_language.and_then(Locale::parse) {
        return locale;
    }
    for var in ["VESICLE_LANG", "LC_ALL", "LANG"] {
        if let Some(raw) = env(var) {
            if is_posix_c_locale(&raw) {
                return Locale::En;
            }
            if let Some(locale) = Locale::parse(&raw) {
                return locale;
            }
        }
    }
    Locale::En
}

pub fn resolve_locale_from_env(settings_language: Option<&str>) -> Locale {
    resolve_locale(settings_language, &|key| std::env::var(key).ok())
}

pub fn current_locale() -> Locale {
    Locale::from_u8(CURRENT_LOCALE.load(Ordering::Relaxed))
}

pub fn set_locale(locale: Locale) {
    CURRENT_LOCALE.store(locale as u8, Ordering::Relaxed);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParamValue {
    Text(String),
    Count(usize),
}

impl ParamValue {
    fn as_count(&self) -> Option<usize> {
        match self {
            Self::Count(n) => Some(*n),
            Self::Text(text) => text.parse::<usize>().ok(),
        }
    }
}

impl fmt::Display for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.write_str(text),
            Self::Count(count) => write!(f, "{count}"),
        }
    }
}

impl From<&str> for ParamValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for ParamValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<usize> for ParamValue {
    fn from(value: usize) -> Self {
        Self::Count(value)
    }
}

impl From<u32> for ParamValue {
    fn from(value: u32) -> Self {
        Self::Count(value as usize)
    }
}

impl From<u64> for ParamValue {
    fn from(value: u64) -> Self {
        Self::Count(usize::try_from(value).unwrap_or(usize::MAX))
    }
}

/// Deferred message descriptor so callers store semantic keys + parameters
/// instead of pre-translated strings, allowing instant locale hot-switching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalizedMessage {
    pub key: MessageKey,
    pub params: Vec<(&'static str, ParamValue)>,
}

impl LocalizedMessage {
    pub fn new(key: MessageKey) -> Self {
        Self {
            key,
            params: Vec::new(),
        }
    }

    pub fn with_param(mut self, name: &'static str, value: impl Into<ParamValue>) -> Self {
        self.params.push((name, value.into()));
        self
    }

    pub fn render(&self) -> String {
        self.render_for(current_locale())
    }

    pub fn render_for(&self, locale: Locale) -> String {
        t_for(locale, self.key, &self.params)
    }
}

pub fn t(key: MessageKey, params: &[(&str, ParamValue)]) -> String {
    t_for(current_locale(), key, params)
}

pub fn t_for(locale: Locale, key: MessageKey, params: &[(&str, ParamValue)]) -> String {
    let raw = match template_for(locale, key) {
        Template::Simple(template) => template,
        Template::Plural { one, other } => {
            let count = params
                .iter()
                .rev()
                .find(|(name, _)| *name == "count")
                .and_then(|(_, value)| value.as_count());
            if count == Some(1) { one } else { other }
        }
    };
    interpolate(raw, params)
}

fn interpolate(template: &str, params: &[(&str, ParamValue)]) -> String {
    if params.is_empty() || !template.contains('{') {
        return template.to_owned();
    }
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            output.push('{');
            rest = after_open;
            break;
        };
        let name = &after_open[..close];
        if let Some((_, value)) = params.iter().rev().find(|(k, _)| *k == name) {
            output.push_str(&value.to_string());
        } else {
            output.push('{');
            output.push_str(name);
            output.push('}');
        }
        rest = &after_open[close + 1..];
    }
    output.push_str(rest);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn extract_placeholders(template: &str) -> Result<BTreeSet<String>, String> {
        let mut names = BTreeSet::new();
        let mut chars = template.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch == '{' {
                let start = idx + 1;
                let mut end = None;
                for (inner_idx, inner_ch) in chars.by_ref() {
                    if inner_ch == '}' {
                        end = Some(inner_idx);
                        break;
                    }
                    if inner_ch == '{' {
                        return Err(format!("nested '{{' in template: {template:?}"));
                    }
                }
                let Some(end) = end else {
                    return Err(format!("unclosed '{{' in template: {template:?}"));
                };
                let name = &template[start..end];
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!("invalid placeholder {{{name}}} in {template:?}"));
                }
                names.insert(name.to_owned());
            } else if ch == '}' {
                return Err(format!("stray '}}' in template: {template:?}"));
            }
        }
        Ok(names)
    }

    #[test]
    fn catalog_integrity_check_all_keys_non_empty_and_placeholders_match() {
        const ALLOWED_PREFIXES: [&str; 5] = ["tui.", "setup.", "cli.", "errors.", "common."];
        let mut seen_ids = BTreeSet::new();

        for &key in ALL_MESSAGE_KEYS {
            let id = key.as_str();
            assert!(seen_ids.insert(id), "duplicate catalog message id: {id}");
            assert!(
                ALLOWED_PREFIXES.iter().any(|prefix| id.starts_with(prefix)),
                "message id {id} must live in a foundational namespace"
            );

            let en = template_for(Locale::En, key);
            let zh = template_for(Locale::ZhCn, key);

            let inspect = |locale: Locale, template: Template| -> BTreeSet<String> {
                match template {
                    Template::Simple(s) => {
                        assert!(!s.trim().is_empty(), "{id} ({locale}) is empty");
                        extract_placeholders(s).unwrap_or_else(|e| panic!("{id} ({locale}): {e}"))
                    }
                    Template::Plural { one, other } => {
                        assert!(!one.trim().is_empty(), "{id} ({locale} one) is empty");
                        assert!(!other.trim().is_empty(), "{id} ({locale} other) is empty");
                        let one_set = extract_placeholders(one)
                            .unwrap_or_else(|e| panic!("{id} ({locale} one): {e}"));
                        let other_set = extract_placeholders(other)
                            .unwrap_or_else(|e| panic!("{id} ({locale} other): {e}"));
                        assert_eq!(
                            one_set, other_set,
                            "{id} ({locale}) plural forms disagree on placeholders"
                        );
                        assert!(
                            one_set.contains("count"),
                            "{id} ({locale}) plural template must contain {{count}}"
                        );
                        one_set
                    }
                }
            };

            let en_placeholders = inspect(Locale::En, en);
            let zh_placeholders = inspect(Locale::ZhCn, zh);
            assert_eq!(
                en_placeholders, zh_placeholders,
                "placeholder drift for {id}: en={en_placeholders:?}, zh-CN={zh_placeholders:?}"
            );
        }
    }

    #[test]
    fn locale_parsing_normalizes_codesets_modifiers_and_variants() {
        assert_eq!(Locale::parse("en"), Some(Locale::En));
        assert_eq!(Locale::parse("en_US.UTF-8"), Some(Locale::En));
        assert_eq!(Locale::parse("en-GB@euro"), Some(Locale::En));
        assert_eq!(Locale::parse("zh"), Some(Locale::ZhCn));
        assert_eq!(Locale::parse("zh_CN.UTF-8"), Some(Locale::ZhCn));
        assert_eq!(Locale::parse("zh-Hans-CN"), Some(Locale::ZhCn));
        assert_eq!(
            Locale::parse("zh_Hans.UTF-8@collation=pinyin"),
            Some(Locale::ZhCn)
        );

        assert_eq!(Locale::parse(""), None);
        assert_eq!(Locale::parse("C"), None);
        assert_eq!(Locale::parse("POSIX"), None);
        assert_eq!(Locale::parse("fr_FR.UTF-8"), None);
        assert_eq!(Locale::parse("zh_TW.UTF-8"), None);
    }

    #[test]
    fn locale_resolution_precedence_and_fallback() {
        let env_from = |pairs: &[(&str, &str)]| {
            let map: BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |key: &str| map.get(key).cloned()
        };

        // settings.yaml wins over everything
        assert_eq!(
            resolve_locale(
                Some("zh-CN"),
                &env_from(&[
                    ("VESICLE_LANG", "en"),
                    ("LC_ALL", "en_US.UTF-8"),
                    ("LANG", "en_US.UTF-8")
                ]),
            ),
            Locale::ZhCn
        );

        // VESICLE_LANG wins over LC_ALL and LANG
        assert_eq!(
            resolve_locale(
                None,
                &env_from(&[("VESICLE_LANG", "zh_CN.UTF-8"), ("LC_ALL", "en_US.UTF-8")]),
            ),
            Locale::ZhCn
        );

        // Unsupported VESICLE_LANG falls through to LC_ALL
        assert_eq!(
            resolve_locale(
                None,
                &env_from(&[("VESICLE_LANG", "fr_FR"), ("LC_ALL", "zh_Hans_CN.UTF-8")]),
            ),
            Locale::ZhCn
        );

        // LC_ALL wins over LANG
        assert_eq!(
            resolve_locale(
                None,
                &env_from(&[("LC_ALL", "en_US.UTF-8"), ("LANG", "zh_CN.UTF-8")]),
            ),
            Locale::En
        );

        // LANG used when higher tiers absent
        assert_eq!(
            resolve_locale(None, &env_from(&[("LANG", "zh_CN.UTF-8")])),
            Locale::ZhCn
        );

        // Unsupported everywhere -> En fallback
        assert_eq!(
            resolve_locale(Some("ja_JP"), &env_from(&[("LANG", "fr_FR.UTF-8")])),
            Locale::En
        );

        // POSIX C / POSIX / C.UTF-8 overrides resolve immediately to En instead of falling through
        for posix in ["C", "POSIX", "C.UTF-8", "C.utf8"] {
            assert_eq!(
                resolve_locale(
                    None,
                    &env_from(&[("LC_ALL", posix), ("LANG", "zh_CN.UTF-8")])
                ),
                Locale::En,
                "LC_ALL={posix} must override LANG=zh_CN.UTF-8"
            );
            assert_eq!(
                resolve_locale(
                    None,
                    &env_from(&[("VESICLE_LANG", posix), ("LC_ALL", "zh_CN.UTF-8")]),
                ),
                Locale::En,
                "VESICLE_LANG={posix} must override LC_ALL=zh_CN.UTF-8"
            );
        }
    }

    #[test]
    fn interpolation_plurals_and_deferred_localized_message() {
        assert_eq!(
            t_for(
                Locale::En,
                MessageKey::TuiFoldedLines,
                &[("count", 1usize.into())]
            ),
            "1 line folded"
        );
        assert_eq!(
            t_for(
                Locale::En,
                MessageKey::TuiFoldedLines,
                &[("count", 4usize.into())]
            ),
            "4 lines folded"
        );
        assert_eq!(
            t_for(
                Locale::ZhCn,
                MessageKey::TuiFoldedLines,
                &[("count", 1usize.into())]
            ),
            "已折叠 1 行"
        );
        assert_eq!(
            t_for(
                Locale::ZhCn,
                MessageKey::TuiFoldedLines,
                &[("count", 4usize.into())]
            ),
            "已折叠 4 行"
        );

        let message = LocalizedMessage::new(MessageKey::TuiScrollPosition)
            .with_param("start", 2usize)
            .with_param("end", 8usize)
            .with_param("total", 20usize);
        assert_eq!(message.render_for(Locale::En), "lines 2-8 of 20");
        assert_eq!(message.render_for(Locale::ZhCn), "第 2-8 行 / 共 20 行");
    }
}
