//! In-memory recipe ops for the JVM wrapper: date parse, dedupe, and comparisons.
//!
//! Payload is one UTF-8 JSON object. `op` is `parse_date`, `dedupe`, or `split_filter`.
//! `dataset` is a serde `DataSet`. The result envelope's `interchange.matched` is the
//! kept `DataSet`. Date parse and comparisons also return `interchange.held_aside`.

use crate::parity_support::{json_err, json_ok, write_slice, RdpJsonSlice};
use std::ffi::CStr;
use std::os::raw::c_char;

#[cfg(feature = "link-main")]
fn recipe_ops_linked(payload: &str) -> Result<serde_json::Value, String> {
    use rust_data_processing::pipeline::{DataFrame, DedupeKeep};
    use rust_data_processing::types::{DataSet, Value};

    let body: serde_json::Value =
        serde_json::from_str(payload).map_err(|e| format!("recipe JSON: {e}"))?;
    let op = body
        .get("op")
        .and_then(|v| v.as_str())
        .ok_or("recipe JSON requires string op")?;
    let dataset: DataSet = serde_json::from_value(
        body.get("dataset")
            .cloned()
            .ok_or("recipe JSON requires dataset")?,
    )
    .map_err(|e| format!("dataset: {e}"))?;
    let frame = DataFrame::from_dataset(&dataset).map_err(|e| e.to_string())?;

    match op {
        "parse_date" => {
            let column = req_str(&body, "column")?;
            let format = req_str(&body, "format")?;
            let split = frame
                .parse_date(&column, &format)
                .map_err(|e| e.to_string())?;
            let matched = split.matched.collect().map_err(|e| e.to_string())?;
            let held = split.held_aside.collect().map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "kind": "recipe_parse_date",
                "matched": serde_json::to_value(&matched).map_err(|e| e.to_string())?,
                "held_aside": serde_json::to_value(&held).map_err(|e| e.to_string())?,
            }))
        }
        "dedupe" => {
            let columns = body
                .get("columns")
                .and_then(|v| v.as_array())
                .ok_or("dedupe requires columns")?;
            let keys: Vec<&str> = columns
                .iter()
                .map(|v| v.as_str().ok_or("dedupe column names must be strings"))
                .collect::<Result<Vec<_>, _>>()?;
            let keep = match body.get("keep").and_then(|v| v.as_str()).unwrap_or("first") {
                "first" => DedupeKeep::First,
                "last" => DedupeKeep::Last,
                other => return Err(format!("dedupe keep must be first or last, got {other}")),
            };
            let out = frame.dedupe(&keys, keep).map_err(|e| e.to_string())?;
            let matched = out.collect().map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "kind": "recipe_dedupe",
                "matched": serde_json::to_value(&matched).map_err(|e| e.to_string())?,
            }))
        }
        "split_filter" => {
            let column = req_str(&body, "column")?;
            let predicate_name = req_str(&body, "predicate")?;
            let value = match body.get("value") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(
                    serde_json::from_value::<Value>(v.clone())
                        .map_err(|e| format!("comparison value: {e}"))?,
                ),
            };
            let predicate = comparison_predicate(&column, &predicate_name, value)?;
            let split = frame.split_filter(predicate).map_err(|e| e.to_string())?;
            let matched = split.matched.collect().map_err(|e| e.to_string())?;
            let held = split.held_aside.collect().map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "kind": "recipe_split_filter",
                "matched": serde_json::to_value(&matched).map_err(|e| e.to_string())?,
                "held_aside": serde_json::to_value(&held).map_err(|e| e.to_string())?,
            }))
        }
        other => Err(format!(
            "unknown recipe op {other}; expected parse_date, dedupe, or split_filter"
        )),
    }
}

#[cfg(feature = "link-main")]
fn req_str(body: &serde_json::Value, key: &str) -> Result<String, String> {
    body.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| format!("recipe JSON requires string {key}"))
}

#[cfg(feature = "link-main")]
fn comparison_predicate(
    column: &str,
    op: &str,
    value: Option<rust_data_processing::types::Value>,
) -> Result<rust_data_processing::pipeline::Predicate, String> {
    use rust_data_processing::pipeline::Predicate;
    use rust_data_processing::types::Value;
    let column = column.to_owned();
    let need = |value: Option<Value>| -> Result<Value, String> {
        value.ok_or_else(|| format!("comparison {op} requires value"))
    };
    Ok(match op {
        "eq" => Predicate::Eq {
            column,
            value: need(value)?,
        },
        "neq" => Predicate::Neq {
            column,
            value: need(value)?,
        },
        "gt" => Predicate::Gt {
            column,
            value: need(value)?,
        },
        "gte" => Predicate::Gte {
            column,
            value: need(value)?,
        },
        "lt" => Predicate::Lt {
            column,
            value: need(value)?,
        },
        "lte" => Predicate::Lte {
            column,
            value: need(value)?,
        },
        "is_blank" => Predicate::IsBlank { column },
        "not_blank" => Predicate::NotNull { column },
        other => {
            return Err(format!(
            "unknown comparison {other}; expected eq, neq, gt, gte, lt, lte, is_blank, not_blank"
        ))
        }
    })
}

#[cfg(not(feature = "link-main"))]
fn recipe_ops_linked(payload: &str) -> Result<serde_json::Value, String> {
    let _ = payload;
    Err("rebuild rdp_jvm_sys with --features link-main (or jvm_ffi / full)".into())
}

/// Apply one recipe op. `payload_json` is a NUL-terminated UTF-8 object.
#[no_mangle]
pub unsafe extern "C" fn rdp_recipe_ops_json(out: *mut RdpJsonSlice, payload_json: *const c_char) {
    let slice = if payload_json.is_null() {
        json_err("recipe payload: null pointer")
    } else {
        match unsafe { CStr::from_ptr(payload_json) }.to_str() {
            Ok(payload) => match recipe_ops_linked(payload) {
                Ok(interchange) => json_ok(interchange),
                Err(err) => json_err(err),
            },
            Err(err) => json_err(format!("recipe payload: invalid UTF-8: {err}")),
        }
    };
    unsafe { write_slice(out, slice) }
}

#[cfg(all(test, feature = "link-main"))]
mod tests {
    use super::recipe_ops_linked;

    #[test]
    fn fixture_payloads_match_the_java_example() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/recipe_surface");
        let parsed = recipe_ops_linked(
            &std::fs::read_to_string(root.join("parse_date.payload.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["kind"], "recipe_parse_date");
        assert_eq!(parsed["matched"]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["held_aside"]["rows"].as_array().unwrap().len(), 2);
        assert!(parsed["matched"]["rows"][0][2].get("Date").is_some());
        assert_eq!(parsed["held_aside"]["rows"][0][2]["Utf8"], "not-a-date");

        let deduped =
            recipe_ops_linked(&std::fs::read_to_string(root.join("dedupe.payload.json")).unwrap())
                .unwrap();
        assert_eq!(deduped["matched"]["rows"][0][1]["Utf8"], "Ada");
        assert_eq!(deduped["matched"]["rows"][1][1]["Utf8"], "Lin");

        let compared = recipe_ops_linked(
            &std::fs::read_to_string(root.join("split_filter.payload.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(compared["matched"]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(compared["matched"]["rows"][0][0]["Int64"], 2);
        assert_eq!(compared["held_aside"]["rows"][0][0]["Int64"], 1);
    }
}
