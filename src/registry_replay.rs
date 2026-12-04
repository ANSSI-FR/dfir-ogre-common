use dfir_nt_hive::{
    HiveLog, LogSlot, PrimaryProbe, ReplayLimits, ReplayOutcome, probe_primary, replay_hive,
};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PySequence},
};
use serde_json::{Value, json};

/// Inspect the first sector of a prospective primary hive.
///
/// The physical file size is supplied separately so a caller can classify a
/// primary without loading its bins or looking for its companions.
#[pyfunction]
pub(crate) fn probe_registry_hive(header: &Bound<'_, PyBytes>, file_size: usize) -> String {
    probe_diagnostics(header.as_bytes(), file_size).to_string()
}

fn probe_diagnostics(header: &[u8], file_size: usize) -> Value {
    let (status, sequences, reason) = match probe_primary(header, file_size) {
        PrimaryProbe::NotRegistry => ("not_hive", None, None),
        PrimaryProbe::Clean { sequences } => ("clean", Some(sequences), None),
        PrimaryProbe::Dirty { sequences } => ("dirty", Some(sequences), None),
        PrimaryProbe::Invalid { sequences, reason } => {
            ("unrecovered", sequences, Some(reason.as_str()))
        }
    };
    json!({
        "status": status,
        "primary_sequences": sequences,
        "reason": reason,
    })
}

/// Replay explicitly supplied primary hive and journal bytes.
///
/// Borrow the immutable Python buffers for the native operation and release
/// the interpreter lock while validating and applying log entries.
#[pyfunction]
pub(crate) fn recover_registry_hive<'py>(
    py: Python<'py>,
    primary: &Bound<'py, PyBytes>,
    logs: &Bound<'py, PySequence>,
) -> PyResult<(Option<Bound<'py, PyBytes>>, String)> {
    let count = logs.len()?;
    if count > 3 {
        return Err(PyValueError::new_err(
            "At most three registry log slots are allowed",
        ));
    }

    let mut inputs = Vec::with_capacity(count);
    for index in 0..count {
        let (name, bytes) = logs
            .get_item(index)?
            .extract::<(String, Bound<'py, PyBytes>)>()?;
        let slot = match name.as_str() {
            "log" => LogSlot::Log,
            "log1" => LogSlot::Log1,
            "log2" => LogSlot::Log2,
            _ => {
                return Err(PyValueError::new_err(format!(
                    "Unknown registry log slot {name:?}"
                )));
            }
        };
        if inputs.iter().any(|(seen, _)| *seen == slot) {
            return Err(PyValueError::new_err(format!(
                "Duplicate registry log slot {name:?}"
            )));
        }
        inputs.push((slot, bytes));
    }
    let hive_logs: Vec<_> = inputs
        .iter()
        .map(|(slot, bytes)| HiveLog {
            slot: *slot,
            bytes: bytes.as_bytes(),
        })
        .collect();

    let primary = primary.as_bytes();
    let outcome = py.detach(|| replay_hive(primary, &hive_logs, ReplayLimits::default()));
    let diagnostic = replay_diagnostics(&outcome).to_string();
    let recovered = outcome
        .recovered
        .map(|bytes| {
            PyBytes::new_with(py, bytes.len(), |output| {
                output.copy_from_slice(&bytes);
                Ok(())
            })
        })
        .transpose()?;
    Ok((recovered, diagnostic))
}

fn replay_diagnostics(outcome: &ReplayOutcome) -> Value {
    let logs: Vec<_> = outcome
        .logs
        .iter()
        .map(|log| {
            json!({
                "slot": log.slot.as_str(),
                "format": log.format.map(|format| format.as_str()),
                "disposition": log.disposition.as_str(),
                "reason": log.reason.map(|reason| reason.as_str()),
                "first_sequence": log.first_sequence,
                "last_sequence": log.last_sequence,
                "offset": log.offset,
                "sequence": log.sequence,
            })
        })
        .collect();
    json!({
        "status": outcome.status.as_str(),
        "primary_sequences": outcome.primary_sequences,
        "last_applied_sequence": outcome.last_applied_sequence,
        "recovered_sequences": outcome.recovered_sequences,
        "entries_applied": outcome.entries_applied,
        "reason": outcome.reason.map(|reason| reason.as_str()),
        "logs": logs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIVE: &[u8] = include_bytes!("../test_data/hive/testhive");

    #[test]
    fn clean_hive_probe_acquires_only_the_base_sector() {
        let report = probe_diagnostics(&HIVE[..512], HIVE.len());
        assert_eq!(report["status"], "clean");
        assert!(report["primary_sequences"].is_array());

        let report = probe_diagnostics(b"unrelated", 9);
        assert_eq!(report["status"], "not_hive");
    }

    #[test]
    fn damaged_hive_returns_a_diagnostic_with_no_copy() {
        let mut bad = HIVE.to_vec();
        bad[508] ^= 1;
        let outcome = replay_hive(&bad, &[], ReplayLimits::default());
        let report = replay_diagnostics(&outcome);
        assert!(outcome.recovered.is_none());
        assert_eq!(report["status"], "unrecovered");
        assert_eq!(report["reason"], "invalid_checksum");
        assert_eq!(report["entries_applied"], 0);
    }
}
