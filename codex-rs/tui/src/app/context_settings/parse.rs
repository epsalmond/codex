//! Parsers for custom `/context` numeric and threshold inputs.
//!
//! Input rules mirror `codex-rs/docs/shake.md` and the backend constraints in
//! `codex-rs/core/src/session/context_settings.rs`.

use codex_app_server_protocol::ThreadCompactionThreshold;
use codex_app_server_protocol::ThreadShakeThreshold;

/// Parse a custom auto-Shake threshold input.
///
/// Accepts:
/// - `"off"` (case-insensitive)
/// - explicit percentage `1%..=100%`
/// - token counts with optional `k`/`m` suffix (`160k`, `1.5m`, `160000`)
/// - bare integer `1..=100` as percent, `> 100` as absolute tokens
pub(crate) fn parse_shake_threshold(raw: &str) -> Result<ThreadShakeThreshold, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Enter `off`, a percent (1%–100%), or a positive token count (for example `160k`)."
                .to_string(),
        );
    }
    if trimmed.eq_ignore_ascii_case("off") {
        return Ok(ThreadShakeThreshold::Off);
    }
    if let Some(percent_str) = trimmed.strip_suffix('%') {
        let percent = parse_clean_i64(percent_str)
            .ok_or_else(|| format!("Invalid auto-shake percent `{trimmed}`: expected 1%–100%."))?;
        if (1..=100).contains(&percent) {
            return Ok(ThreadShakeThreshold::Percent { percent });
        }
        return Err(format!(
            "Invalid auto-shake percent `{trimmed}`: percent must be between 1% and 100%."
        ));
    }

    if has_token_suffix(trimmed) {
        let tokens = parse_token_count(trimmed).ok_or_else(|| {
            format!("Invalid auto-shake token count `{trimmed}`: expected a positive number such as `160k` or `160000`.")
        })?;
        if tokens > 0 {
            return Ok(ThreadShakeThreshold::Tokens { tokens });
        }
        return Err(format!(
            "Invalid auto-shake token count `{trimmed}`: token threshold must be greater than 0."
        ));
    }

    let bare = parse_clean_i64(trimmed).ok_or_else(|| {
        format!(
            "Invalid auto-shake threshold `{trimmed}`: enter `off`, `1%`–`100%`, or tokens such as `160k`."
        )
    })?;
    if bare <= 0 {
        return Err(format!(
            "Invalid auto-shake threshold `{trimmed}`: value must be greater than 0 (or `off`)."
        ));
    }
    if bare <= 100 {
        Ok(ThreadShakeThreshold::Percent { percent: bare })
    } else {
        Ok(ThreadShakeThreshold::Tokens { tokens: bare })
    }
}

/// Parse a custom compaction threshold input.
///
/// Accepts `"default"` / `"model default"` / `"modelDefault"` or a positive token count.
/// Automatic compaction has no `off` setting.
pub(crate) fn parse_compaction_threshold(raw: &str) -> Result<ThreadCompactionThreshold, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Enter `default` (model default) or a positive token count such as `200k`.".to_string(),
        );
    }
    let normalized = trimmed.to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "default" | "model default" | "model-default" | "model_default" | "modeldefault"
    ) {
        return Ok(ThreadCompactionThreshold::ModelDefault);
    }
    if normalized == "off" {
        return Err(
            "Automatic compaction cannot be turned off; enter `default` or a positive token count."
                .to_string(),
        );
    }
    if trimmed.ends_with('%') {
        return Err(format!(
            "Invalid compaction threshold `{trimmed}`: compaction threshold uses tokens or `default`, not percent."
        ));
    }
    let tokens = parse_token_count(trimmed).ok_or_else(|| {
        format!(
            "Invalid compaction threshold `{trimmed}`: enter `default` or a positive token count such as `200k`."
        )
    })?;
    if tokens <= 0 {
        return Err(format!(
            "Invalid compaction threshold `{trimmed}`: token threshold must be greater than 0."
        ));
    }
    Ok(ThreadCompactionThreshold::Tokens { tokens })
}

/// Parse a percentage in `0..=100` (optional trailing `%`).
pub(crate) fn parse_percent_0_to_100(raw: &str, label: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    let number_str = trimmed.strip_suffix('%').unwrap_or(trimmed);
    let value = parse_clean_i64(number_str).ok_or_else(|| {
        format!("Invalid {label} `{trimmed}`: expected an integer from 0 to 100.")
    })?;
    if (0..=100).contains(&value) {
        Ok(value)
    } else {
        Err(format!(
            "Invalid {label} `{trimmed}`: value must be between 0 and 100."
        ))
    }
}

/// Parse post-turn compaction percent (`0..=100`, or `"off"` for `0`).
pub(crate) fn parse_post_turn_compaction_percent(raw: &str) -> Result<u8, String> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Ok(0);
    }
    let value = parse_percent_0_to_100(trimmed, "post-turn compaction percent")?;
    u8::try_from(value).map_err(|_| {
        format!(
            "Invalid post-turn compaction percent `{trimmed}`: value must be between 0 and 100."
        )
    })
}

/// Parse a nonnegative token count (`>= 0`, supports `k`/`m` suffix).
pub(crate) fn parse_nonnegative_tokens(raw: &str, label: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    let tokens = parse_token_count(trimmed).ok_or_else(|| {
        format!("Invalid {label} `{trimmed}`: enter 0 or a token count such as `4k` or `4000`.")
    })?;
    if tokens < 0 {
        return Err(format!(
            "Invalid {label} `{trimmed}`: value must be 0 or greater."
        ));
    }
    Ok(tokens)
}

/// Parse a strictly positive token count (`> 0`, supports `k`/`m` suffix).
pub(crate) fn parse_positive_tokens(raw: &str, label: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    let tokens = parse_token_count(trimmed).ok_or_else(|| {
        format!(
            "Invalid {label} `{trimmed}`: enter a positive token count such as `120k` or `272000`."
        )
    })?;
    if tokens <= 0 {
        return Err(format!(
            "Invalid {label} `{trimmed}`: value must be greater than 0."
        ));
    }
    Ok(tokens)
}

fn has_token_suffix(value: &str) -> bool {
    matches!(value.as_bytes().last(), Some(b'k' | b'K' | b'm' | b'M'))
}

fn parse_clean_i64(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|ch| *ch != '_' && *ch != ',')
        .collect();
    cleaned.parse::<i64>().ok()
}

fn parse_token_count(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (number_part, multiplier) = match trimmed.as_bytes().last() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 1_000_i64),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 1_000_000_i64),
        _ => return parse_clean_i64(trimmed),
    };
    let cleaned: String = number_part
        .trim()
        .chars()
        .filter(|ch| *ch != '_' && *ch != ',')
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(whole) = cleaned.parse::<i64>() {
        return whole.checked_mul(multiplier);
    }
    // Support simple decimal suffixed forms such as `1.5m` or `12.5k`.
    let (whole_str, frac_str) = cleaned.split_once('.')?;
    if whole_str.starts_with('-')
        || frac_str.is_empty()
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = if whole_str.is_empty() {
        0_i64
    } else {
        whole_str.parse::<i64>().ok()?
    };
    if whole < 0 {
        return None;
    }
    let scale = 10_i64.checked_pow(u32::try_from(frac_str.len()).ok()?)?;
    if multiplier % scale != 0 {
        return None;
    }
    let frac = frac_str.parse::<i64>().ok()?;
    let base = whole.checked_mul(multiplier)?;
    let extra = frac.checked_mul(multiplier / scale)?;
    base.checked_add(extra)
}
