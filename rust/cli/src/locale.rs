//! Startup locale resolution (`en` / `zh-CN`) and localized human-facing CLI
//! help and usage messages. Never alters machine JSON outputs or error codes.

use std::ffi::OsString;

use vesicle_config::user_settings;
use vesicle_i18n::{Locale, MessageKey, resolve_locale_from_env, set_locale, t, t_for};

/// Extracted global `--lang` flag alongside remaining CLI arguments.
#[derive(Clone, Debug)]
pub struct ParsedGlobalLocale {
    pub cli_locale: Option<Locale>,
    pub remaining_args: Vec<OsString>,
}

/// Strip a global `--lang <en|zh-CN>` or `--lang=<en|zh-CN>` flag from `args`
/// without disturbing subcommand flags or positional arguments.
///
/// Only strips `--lang` when it appears at the top level OR inside `tui`/`setup`
/// invocations, so JSON-subcommand flags are never unexpectedly modified.
pub fn extract_lang_flag(args: &[OsString]) -> Result<ParsedGlobalLocale, String> {
    let fallback_locale = resolve_default_locale();
    set_locale(fallback_locale);
    let mut cli_locale: Option<Locale> = None;
    let mut remaining = Vec::with_capacity(args.len());
    let mut iter = args.iter().peekable();
    let mut index = 0usize;

    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            remaining.push(arg.clone());
            index += 1;
            continue;
        };
        let is_tui_or_setup = remaining
            .first()
            .and_then(|first| first.to_str())
            .is_some_and(|cmd| matches!(cmd, "tui" | "setup"));
        let allow_here = index == 0 || is_tui_or_setup;

        if allow_here && text == "--lang" {
            let Some(val_os) = iter.next() else {
                return Err(t(
                    MessageKey::ErrorConfigInvalidLanguage,
                    &[("value", "".into())],
                ));
            };
            let val = val_os.to_str().unwrap_or("");
            let parsed = Locale::parse(val).ok_or_else(|| {
                t(
                    MessageKey::ErrorConfigInvalidLanguage,
                    &[("value", val.into())],
                )
            })?;
            cli_locale = Some(parsed);
            index += 2;
            continue;
        }
        if allow_here && let Some(val) = text.strip_prefix("--lang=") {
            let parsed = Locale::parse(val).ok_or_else(|| {
                t(
                    MessageKey::ErrorConfigInvalidLanguage,
                    &[("value", val.into())],
                )
            })?;
            cli_locale = Some(parsed);
            index += 1;
            continue;
        }
        remaining.push(arg.clone());
        index += 1;
    }

    Ok(ParsedGlobalLocale {
        cli_locale,
        remaining_args: remaining,
    })
}

fn resolve_default_locale() -> Locale {
    let settings_lang = user_settings().ok().and_then(|s| s.language);
    resolve_locale_from_env(settings_lang.as_deref())
}

/// Resolve and activate the startup locale using exact precedence:
/// `--lang` > `settings.yaml language` > `VESICLE_LANG` > `LC_ALL` > `LANG` > `Locale::En`.
pub fn init_startup_locale(cli_locale: Option<Locale>) -> Locale {
    let locale = cli_locale.unwrap_or_else(resolve_default_locale);
    set_locale(locale);
    locale
}

pub fn localized_tty_required(locale: Locale) -> String {
    t_for(locale, MessageKey::CliInteractiveTtyRequired, &[])
}

pub fn localized_help(locale: Locale) -> String {
    t_for(locale, MessageKey::CliHelp, &[])
}

pub fn localized_tui_help(locale: Locale) -> String {
    t_for(locale, MessageKey::CliTuiHelp, &[])
}

pub fn localized_setup_help(locale: Locale) -> String {
    t_for(locale, MessageKey::CliSetupHelp, &[])
}

pub fn localized_product_help(locale: Locale) -> String {
    t_for(locale, MessageKey::CliProductHelp, &[])
}

pub fn localized_product_tui_help(locale: Locale) -> String {
    t_for(locale, MessageKey::CliProductTuiHelp, &[])
}

pub fn localized_product_setup_help(locale: Locale) -> String {
    t_for(locale, MessageKey::CliProductSetupHelp, &[])
}

pub fn localized_unsupported_args(locale: Locale) -> String {
    t_for(locale, MessageKey::CliUnsupportedArguments, &[])
}

pub fn localized_config_usage(locale: Locale) -> String {
    t_for(locale, MessageKey::CliInvalidConfigUsage, &[])
}
