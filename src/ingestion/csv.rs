//! CSV ingestion implementation.

use std::path::Path;

use crate::error::{IngestionError, IngestionResult};
use crate::types::{DataSet, DataType, Schema, Value, parse_iso_date};

use polars::prelude::*;

use super::polars_bridge::{dataframe_to_dataset, polars_error_to_ingestion};

/// Ingest a CSV file into an in-memory [`DataSet`].
///
/// Rules:
///
/// - CSV must have headers.
/// - Headers must contain all schema fields (order can differ).
/// - Each value is parsed according to the schema field type.
pub fn ingest_csv_from_path(path: impl AsRef<Path>, schema: &Schema) -> IngestionResult<DataSet> {
    let path = path.as_ref();

    // Phase 1 delegation: use Polars' CSV reader for robust parsing of CSV mechanics
    // (quoting, escaping, delimiter handling, etc.), then convert into our `DataSet`.
    let df = LazyCsvReader::new(path.to_string_lossy().as_ref().into())
        .with_has_header(true)
        .finish()
        .map_err(|e| polars_error_to_ingestion("failed to read csv with polars", e))?
        .collect()
        .map_err(|e| polars_error_to_ingestion("failed to collect csv with polars", e))?;

    dataframe_to_dataset(&df, schema, "column", 2)
}

/// Ingest CSV, using `header_row_index` (0 is the first row) as the header and dropping
/// `skip_footer_rows` data rows from the end before values are parsed.
///
/// `header_row_index == None` means row 0. When the header is row 0 and no footer rows are
/// skipped, this is [`ingest_csv_from_path`].
pub fn ingest_csv_from_path_with_layout(
    path: impl AsRef<Path>,
    schema: &Schema,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<DataSet> {
    let header_row_index = header_row_index.unwrap_or(0);
    if header_row_index == 0 && skip_footer_rows == 0 {
        return ingest_csv_from_path(path, schema);
    }
    let table = read_csv_table(path.as_ref(), header_row_index, skip_footer_rows)?;
    dataset_from_csv_table(&table, schema)
}

/// Infer a schema after applying the same header and footer layout as
/// [`ingest_csv_from_path_with_layout`]. Types are the lossy set used by path inference
/// (`Int64`, `Float64`, `Bool`, `Utf8`).
pub fn infer_csv_schema_with_layout(
    path: impl AsRef<Path>,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<Schema> {
    let table = read_csv_table(
        path.as_ref(),
        header_row_index.unwrap_or(0),
        skip_footer_rows,
    )?;
    Ok(infer_schema_from_csv_table(&table))
}

struct CsvTable {
    headers: csv::StringRecord,
    /// `(1-based file row, record)`.
    rows: Vec<(usize, csv::StringRecord)>,
}

fn read_csv_table(
    path: &Path,
    header_row_index: usize,
    skip_footer_rows: usize,
) -> IngestionResult<CsvTable> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_path(path)?;
    let mut all: Vec<csv::StringRecord> = Vec::new();
    for rec in rdr.records() {
        all.push(rec?);
    }
    if header_row_index >= all.len() {
        return Err(IngestionError::SchemaMismatch {
            message: format!(
                "header_row_index {header_row_index} is past the end of the file ({} row(s))",
                all.len()
            ),
        });
    }
    // Rows after the header. A header on the final row has none, whether or not
    // footer rows are skipped. `header_row_index >= all.len()` is already rejected.
    let data_rows = all.len() - header_row_index - 1;
    if skip_footer_rows > data_rows {
        return Err(IngestionError::SchemaMismatch {
            message: format!(
                "skip_footer_rows ({skip_footer_rows}) exceeds data row count ({data_rows})"
            ),
        });
    }
    if data_rows == 0 {
        return Err(IngestionError::SchemaMismatch {
            message: format!(
                "header_row_index {header_row_index} is the last row of the file ({} row(s)); no data rows",
                all.len()
            ),
        });
    }
    let data_end = all.len() - skip_footer_rows;
    let headers = all[header_row_index].clone();
    let rows = all
        .into_iter()
        .enumerate()
        .skip(header_row_index + 1)
        .take(data_end.saturating_sub(header_row_index + 1))
        .map(|(idx, rec)| (idx + 1, rec))
        .collect();
    Ok(CsvTable { headers, rows })
}

fn dataset_from_csv_table(table: &CsvTable, schema: &Schema) -> IngestionResult<DataSet> {
    let mut col_idxs = Vec::with_capacity(schema.fields.len());
    for field in &schema.fields {
        match table.headers.iter().position(|h| h == field.name) {
            Some(idx) => col_idxs.push(idx),
            None => {
                return Err(IngestionError::SchemaMismatch {
                    message: format!(
                        "missing required column '{field}'. headers={headers:?}",
                        headers = table.headers.iter().collect::<Vec<_>>(),
                        field = field.name
                    ),
                });
            }
        }
    }

    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(table.rows.len());
    for (user_row, record) in &table.rows {
        let mut row: Vec<Value> = Vec::with_capacity(schema.fields.len());
        for (field, &csv_idx) in schema.fields.iter().zip(col_idxs.iter()) {
            let raw = record.get(csv_idx).unwrap_or("");
            row.push(parse_typed_value(
                *user_row,
                &field.name,
                &field.data_type,
                raw,
            )?);
        }
        rows.push(row);
    }
    Ok(DataSet::new(schema.clone(), rows))
}

#[derive(Clone, Copy)]
enum CsvInfer {
    Unknown,
    Bool,
    Int,
    Float,
    Utf8,
}

fn infer_schema_from_csv_table(table: &CsvTable) -> Schema {
    let width = table.headers.len();
    let mut states = vec![CsvInfer::Unknown; width];
    for (_, rec) in &table.rows {
        for (i, cell) in rec.iter().enumerate() {
            if i >= width {
                break;
            }
            observe_csv_cell(&mut states[i], cell.trim());
        }
    }
    let fields = table
        .headers
        .iter()
        .zip(states)
        .map(|(name, st)| {
            let dt = match st {
                CsvInfer::Bool => DataType::Bool,
                CsvInfer::Int => DataType::Int64,
                CsvInfer::Float => DataType::Float64,
                CsvInfer::Utf8 | CsvInfer::Unknown => DataType::Utf8,
            };
            crate::types::Field::new(name, dt)
        })
        .collect();
    Schema::new(fields)
}

fn observe_csv_cell(state: &mut CsvInfer, cell: &str) {
    if cell.is_empty() {
        return;
    }
    let next = if matches!(
        cell.to_ascii_lowercase().as_str(),
        "true" | "false" | "yes" | "no"
    ) {
        CsvInfer::Bool
    } else if cell.parse::<i64>().is_ok() {
        CsvInfer::Int
    } else if cell.parse::<f64>().is_ok() {
        CsvInfer::Float
    } else {
        CsvInfer::Utf8
    };
    *state = match (*state, next) {
        (CsvInfer::Unknown, x) => x,
        (CsvInfer::Utf8, _) | (_, CsvInfer::Utf8) => CsvInfer::Utf8,
        (CsvInfer::Bool, CsvInfer::Bool) => CsvInfer::Bool,
        (CsvInfer::Int, CsvInfer::Int) => CsvInfer::Int,
        (CsvInfer::Float, CsvInfer::Float) => CsvInfer::Float,
        (CsvInfer::Int, CsvInfer::Float) | (CsvInfer::Float, CsvInfer::Int) => CsvInfer::Float,
        _ => CsvInfer::Utf8,
    };
}

/// Ingest CSV data from an existing CSV reader.
pub fn ingest_csv_from_reader<R: std::io::Read>(
    rdr: &mut csv::Reader<R>,
    schema: &Schema,
) -> IngestionResult<DataSet> {
    let headers = rdr.headers()?.clone();

    // Map schema fields -> CSV column indexes (allows re-ordered CSV columns).
    let mut col_idxs = Vec::with_capacity(schema.fields.len());
    for field in &schema.fields {
        match headers.iter().position(|h| h == field.name) {
            Some(idx) => col_idxs.push(idx),
            None => {
                return Err(IngestionError::SchemaMismatch {
                    message: format!(
                        "missing required column '{field}'. headers={:?}",
                        headers.iter().collect::<Vec<_>>(),
                        field = field.name
                    ),
                });
            }
        }
    }

    let mut rows: Vec<Vec<Value>> = Vec::new();
    for (row_idx0, result) in rdr.records().enumerate() {
        // Report 1-based row number for users; +1 again because header is row 1.
        let user_row = row_idx0 + 2;
        let record = result?;

        let mut row: Vec<Value> = Vec::with_capacity(schema.fields.len());
        for (field, &csv_idx) in schema.fields.iter().zip(col_idxs.iter()) {
            let raw = record.get(csv_idx).unwrap_or("");
            row.push(parse_typed_value(
                user_row,
                &field.name,
                &field.data_type,
                raw,
            )?);
        }
        rows.push(row);
    }

    Ok(DataSet::new(schema.clone(), rows))
}

fn parse_typed_value(
    row: usize,
    column: &str,
    data_type: &DataType,
    raw: &str,
) -> IngestionResult<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }

    match data_type {
        DataType::Utf8 => Ok(Value::Utf8(trimmed.to_owned())),
        DataType::Int64 => {
            trimmed
                .parse::<i64>()
                .map(Value::Int64)
                .map_err(|e| IngestionError::ParseError {
                    row,
                    column: column.to_owned(),
                    raw: raw.to_owned(),
                    message: e.to_string(),
                })
        }
        DataType::Float64 => {
            trimmed
                .parse::<f64>()
                .map(Value::Float64)
                .map_err(|e| IngestionError::ParseError {
                    row,
                    column: column.to_owned(),
                    raw: raw.to_owned(),
                    message: e.to_string(),
                })
        }
        DataType::Bool => {
            parse_bool(trimmed)
                .map(Value::Bool)
                .map_err(|message| IngestionError::ParseError {
                    row,
                    column: column.to_owned(),
                    raw: raw.to_owned(),
                    message,
                })
        }
        DataType::Date => {
            parse_iso_date(trimmed)
                .map(Value::Date)
                .ok_or_else(|| IngestionError::ParseError {
                    row,
                    column: column.to_owned(),
                    raw: raw.to_owned(),
                    message: "expected date YYYY-MM-DD".to_string(),
                })
        }
    }
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "t" | "1" | "yes" | "y" => Ok(true),
        "false" | "f" | "0" | "no" | "n" => Ok(false),
        _ => Err("expected bool (true/false/1/0/yes/no)".to_string()),
    }
}
