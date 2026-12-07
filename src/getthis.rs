//! Reconcile the original GetThis index identifiers with an encoded sample basename.
use std::sync::LazyLock;

use pyo3::{exceptions::PyValueError, prelude::*};
use regex::Regex;

static MEMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^([0-9a-f]+)_[0-9a-f]+_[0-9a-f]+_[0-9]+_(.+)_",
        r"\{([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})\}\.data$",
    ))
    .unwrap()
});

fn volume_id(value: &str) -> &str {
    let digits = value.strip_prefix("0x").unwrap_or(value);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() && !digits.is_empty() {
        "0"
    } else {
        trimmed
    }
}

/// Return encoded basename (if present), volume and snapshot. Empty IDs are unknown.
#[pyfunction]
#[pyo3(signature = (member_name, volume, snapshot))]
pub fn resolve_getthis_sample(
    member_name: &str,
    volume: Option<&str>,
    snapshot: Option<&str>,
) -> PyResult<(Option<String>, String, String)> {
    let raw_volume = volume.unwrap_or_default().trim().to_ascii_lowercase();
    let raw_snapshot = snapshot.unwrap_or_default().trim();
    let volume = volume_id(&raw_volume);
    let snapshot = raw_snapshot.trim_matches(['{', '}']).to_ascii_lowercase();
    if (!raw_volume.is_empty() && volume.is_empty())
        || (!raw_snapshot.is_empty() && snapshot.is_empty())
    {
        return Err(PyValueError::new_err("Invalid GetThis volume or snapshot"));
    }
    let Some(parts) = MEMBER.captures(member_name) else {
        return Ok((None, volume.to_owned(), snapshot));
    };
    let encoded_volume = parts[1].to_ascii_lowercase();
    let encoded_volume = volume_id(&encoded_volume);
    let encoded_snapshot = parts[3].to_ascii_lowercase();
    if (!volume.is_empty() && volume != encoded_volume)
        || (!snapshot.is_empty() && snapshot != encoded_snapshot)
    {
        return Err(PyValueError::new_err(format!(
            "GetThis index volume or snapshot conflicts with member {member_name:?}"
        )));
    }
    Ok((
        Some(parts[2].to_owned()),
        encoded_volume.to_owned(),
        encoded_snapshot,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_legacy_and_indexed_members_without_losing_live_snapshot() {
        let live = "00000000-0000-0000-0000-000000000000";
        let member = format!("00AB_1_2_3_OBJECTS.DATA_{{{live}}}.data");
        let expected = (
            Some("OBJECTS.DATA".to_string()),
            "ab".to_string(),
            live.to_string(),
        );
        assert_eq!(
            resolve_getthis_sample(&member, None, None).unwrap(),
            expected
        );
        assert_eq!(
            resolve_getthis_sample(&member, Some("0xAB"), Some(live)).unwrap(),
            expected
        );
        assert!(resolve_getthis_sample(&member, Some("CD"), None).is_err());
        assert!(
            resolve_getthis_sample(&member, None, Some("ad540165-003b-42f3-908e-a730fb88ef42"))
                .is_err()
        );
    }
}
