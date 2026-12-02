use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ConfigError,
    dotenv::{config_space, unquote},
    source::{Line, entries, field},
};

#[derive(Default)]
pub struct ProviderModel {
    pub id: String,
    pub generation: Option<Generation>,
    pub capabilities: BTreeMap<String, bool>,
    pub limits: Option<Limits>,
    pub web_search_default: Option<bool>,
}

#[derive(Default)]
pub struct Generation {
    pub temperature: Option<f64>,
    pub max_tokens: Option<f64>,
}

#[derive(Default)]
pub struct Limits {
    pub context_window: Option<f64>,
    pub max_output_tokens: Option<f64>,
    pub auto_compact: Option<AutoCompact>,
}

#[derive(Default)]
pub struct AutoCompact {
    pub enabled: Option<bool>,
    pub threshold: Option<f64>,
    pub reserve_output_tokens: Option<f64>,
}

pub(super) fn read_models(lines: &[Line<'_>]) -> Result<Vec<ProviderModel>, ConfigError> {
    let mut models = Vec::new();
    let mut ids = BTreeSet::new();
    for item in entries(lines, 6)? {
        let head = item
            .line
            .text
            .strip_prefix("- ")
            .map(|text| text.trim_matches(config_space))
            .ok_or_else(|| item.error("config.invalid_model_entry"))?;
        let mut model = ProviderModel::default();
        if head
            .split_once(':')
            .is_some_and(|(key, _)| key.trim_matches(config_space) == "id")
        {
            model.id = field(head)
                .ok_or_else(|| item.error("config.model_id_missing"))?
                .1;
            read_model_fields(&mut model, item.body)?;
            validate_budget(&model)?;
        } else {
            if !item.body.is_empty() {
                return Err(item.error("config.invalid_model_entry"));
            }
            model.id = unquote(head);
        }
        if !ids.insert(model.id.clone()) {
            return Err(item.error("config.duplicate_model"));
        }
        models.push(model);
    }
    Ok(models)
}

fn read_model_fields(model: &mut ProviderModel, lines: &[Line<'_>]) -> Result<(), ConfigError> {
    for item in entries(lines, 8)? {
        match item.line.text {
            "generation:" => {
                let generation = model.generation.get_or_insert_with(Generation::default);
                for entry in entries(item.body, 10)? {
                    let (key, value) = entry.field()?;
                    let error = || entry.error("config.invalid_generation_value");
                    match key {
                        "temperature" => {
                            generation.temperature = Some(number(&value).ok_or_else(error)?)
                        }
                        "maxTokens" => {
                            generation.max_tokens =
                                Some(positive_integer(&value).ok_or_else(error)?)
                        }
                        _ => return Err(entry.error("config.unknown_generation_field")),
                    }
                }
            }
            "capabilities:" => read_capabilities(&mut model.capabilities, item.body)?,
            "limits:" => read_limits(model.limits.get_or_insert_with(Limits::default), item.body)?,
            _ => {
                let (key, value) = item.field()?;
                match key {
                    "id" => model.id = value,
                    "webSearchDefault" => {
                        model.web_search_default = Some(
                            boolean(&value).ok_or_else(|| item.error("config.invalid_boolean"))?,
                        )
                    }
                    _ => return Err(item.error("config.unknown_model_field")),
                }
            }
        }
    }
    Ok(())
}

fn read_capabilities(
    capabilities: &mut BTreeMap<String, bool>,
    lines: &[Line<'_>],
) -> Result<(), ConfigError> {
    const KEYS: [&str; 9] = [
        "streaming",
        "tools",
        "reasoningTier",
        "reasoningContent",
        "temperature",
        "maxTokens",
        "vision",
        "remoteCompact",
        "builtinWebSearch",
    ];
    for item in entries(lines, 10)? {
        let (key, value) = item.field()?;
        if !KEYS.contains(&key) {
            return Err(item.error("config.unknown_capability_field"));
        }
        capabilities.insert(
            key.into(),
            boolean(&value).ok_or_else(|| item.error("config.invalid_boolean"))?,
        );
    }
    Ok(())
}

fn read_limits(limits: &mut Limits, lines: &[Line<'_>]) -> Result<(), ConfigError> {
    for item in entries(lines, 10)? {
        if item.line.text == "autoCompact:" {
            let compact = limits.auto_compact.get_or_insert_with(AutoCompact::default);
            for field in entries(item.body, 12)? {
                let (key, value) = field.field()?;
                let error = || field.error("config.invalid_auto_compact_value");
                match key {
                    "enabled" => compact.enabled = Some(boolean(&value).ok_or_else(error)?),
                    "threshold" => {
                        compact.threshold = Some(
                            number(&value)
                                .filter(|value| *value > 0.0 && *value < 1.0)
                                .ok_or_else(error)?,
                        )
                    }
                    "reserveOutputTokens" => {
                        compact.reserve_output_tokens =
                            Some(positive_integer(&value).ok_or_else(error)?)
                    }
                    _ => return Err(field.error("config.unknown_auto_compact_field")),
                }
            }
        } else {
            let (key, value) = item.field()?;
            let count =
                positive_integer(&value).ok_or_else(|| item.error("config.invalid_model_limit"))?;
            match key {
                "contextWindow" => limits.context_window = Some(count),
                "maxOutputTokens" => limits.max_output_tokens = Some(count),
                _ => return Err(item.error("config.unknown_limits_field")),
            }
        }
    }
    Ok(())
}

fn validate_budget(model: &ProviderModel) -> Result<(), ConfigError> {
    let Some(limits) = &model.limits else {
        return Ok(());
    };
    let (Some(context), Some(compact)) = (limits.context_window, &limits.auto_compact) else {
        return Ok(());
    };
    let reserve = compact.reserve_output_tokens;
    let effective = reserve
        .or(model.generation.as_ref().and_then(|value| value.max_tokens))
        .or(limits.max_output_tokens)
        .unwrap_or_default();
    if reserve.is_some_and(|value| value >= context)
        || (compact.enabled != Some(false) && compact.threshold.is_some() && effective >= context)
    {
        return Err("config.invalid_auto_compact_budget".into());
    }
    Ok(())
}

fn boolean(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn number(value: &str) -> Option<f64> {
    let value = value.trim_matches(config_space);
    let parsed = if value.is_empty() {
        0.0
    } else if let Some((radix, digits)) = radix_digits(value) {
        if digits.is_empty() {
            return None;
        }
        digits.chars().try_fold(0.0, |value, digit| {
            digit
                .to_digit(radix)
                .map(|digit| value * f64::from(radix) + f64::from(digit))
        })?
    } else {
        value.parse().ok()?
    };
    parsed.is_finite().then_some(parsed)
}

fn radix_digits(value: &str) -> Option<(u32, &str)> {
    let prefix = value.as_bytes().get(..2)?;
    let radix = match prefix {
        b"0x" | b"0X" => 16,
        b"0o" | b"0O" => 8,
        b"0b" | b"0B" => 2,
        _ => return None,
    };
    Some((radix, &value[2..]))
}

fn positive_integer(value: &str) -> Option<f64> {
    number(value).filter(|value| *value > 0.0 && value.fract() == 0.0)
}
