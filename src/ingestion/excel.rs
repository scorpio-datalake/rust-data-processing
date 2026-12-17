use std::path::Path;

use calamine::{Data, Reader, open_workbook_auto};

use crate::error::{IngestionError, IngestionResult};
use crate::types::{DataSet, DataType, Schema, Value, parse_iso_date, ymd_to_unix_days};

/// Ingest an Excel document (`.xlsx`, `.xls`, `.ods`, etc.) into an in-memory `DataSet`.
///
/// Behavior:
/// - Picks `sheet_name` if provided; otherwise uses the first sheet in the workbook
/// - Detects the first non-empty row as the header row
/// - Validates that all schema fields exist as headers
/// - Reads remaining rows and converts cells into typed `Value`s
pub fn ingest_excel_from_path(
    path: impl AsRef<Path>,
    sheet_name: Option<&str>,
    schema: &Schema,
) -> IngestionResult<DataSet> {
    ingest_excel_from_path_with_layout(path, sheet_name, schema, None, 0)
}

/// Like [`ingest_excel_from_path`], with an explicit header row and footer skip.
///
/// `header_row_index == None` keeps the first non-empty row as the header.
/// `Some(0)` is the first row of the sheet. `skip_footer_rows` drops that many data rows
/// from the end of the sheet before cells are parsed. Named-sheet selection is unchanged.
pub fn ingest_excel_from_path_with_layout(
    path: impl AsRef<Path>,
    sheet_name: Option<&str>,
    schema: &Schema,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<DataSet> {
    let sheets: Option<Vec<&str>> = sheet_name.map(|s| vec![s]);
    ingest_excel_workbook_from_path_with_layout(
        path,
        sheets.as_deref(),
        schema,
        header_row_index,
        skip_footer_rows,
    )
}

/// Ingest multiple sheets from an Excel workbook and concatenate all rows into one `DataSet`.
///
/// - If `sheet_names` is `None`, ingests **all sheets** in workbook order.
/// - If `sheet_names` is `Some(&[...])`, ingests only those sheets (in the provided order).
///
/// Assumption for 1.1.3.1: all tabs share the same header schema.
pub fn ingest_excel_workbook_from_path(
    path: impl AsRef<Path>,
    sheet_names: Option<&[&str]>,
    schema: &Schema,
) -> IngestionResult<DataSet> {
    ingest_excel_workbook_from_path_with_layout(path, sheet_names, schema, None, 0)
}

/// Like [`ingest_excel_workbook_from_path`], applying the header index and footer skip on each sheet.
pub fn ingest_excel_workbook_from_path_with_layout(
    path: impl AsRef<Path>,
    sheet_names: Option<&[&str]>,
    schema: &Schema,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<DataSet> {
    let mut workbook = open_workbook_auto(path)?;

    let sheets: Vec<String> = match sheet_names {
        Some(names) => names.iter().map(|s| s.to_string()).collect(),
        None => workbook.sheet_names().to_vec(),
    };
    if sheets.is_empty() {
        return Err(IngestionError::SchemaMismatch {
            message: "workbook has no sheets".to_string(),
        });
    }

    let mut all_rows: Vec<Vec<Value>> = Vec::new();
    for sheet in sheets {
        let range = workbook.worksheet_range(&sheet)?;
        let mut sheet_rows =
            ingest_sheet_range(&sheet, &range, schema, header_row_index, skip_footer_rows)?;
        all_rows.append(&mut sheet_rows);
    }

    Ok(DataSet::new(schema.clone(), all_rows))
}

/// Infer a schema from an Excel workbook by reading the header row and scanning cell types.
///
/// Heuristic:
/// - Column names come from the first non-empty row (same as ingestion).
/// - Types are inferred as one of: Bool / Int64 / Float64 / Utf8
/// - Mixed-type columns fall back to Utf8.
pub fn infer_excel_schema_from_path(
    path: impl AsRef<Path>,
    sheet_name: Option<&str>,
) -> IngestionResult<Schema> {
    infer_excel_schema_from_path_with_layout(path, sheet_name, None, 0)
}

/// Like [`infer_excel_schema_from_path`], using the same header row and footer skip as ingest.
pub fn infer_excel_schema_from_path_with_layout(
    path: impl AsRef<Path>,
    sheet_name: Option<&str>,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<Schema> {
    let sheets: Option<Vec<&str>> = sheet_name.map(|s| vec![s]);
    infer_excel_schema_workbook_from_path_with_layout(
        path,
        sheets.as_deref(),
        header_row_index,
        skip_footer_rows,
    )
}

/// Infer a schema from multiple sheets of a workbook.
///
/// Assumption: all selected sheets share the same header schema.
pub fn infer_excel_schema_workbook_from_path(
    path: impl AsRef<Path>,
    sheet_names: Option<&[&str]>,
) -> IngestionResult<Schema> {
    infer_excel_schema_workbook_from_path_with_layout(path, sheet_names, None, 0)
}

/// Like [`infer_excel_schema_workbook_from_path`], using the same header row and footer skip as ingest.
pub fn infer_excel_schema_workbook_from_path_with_layout(
    path: impl AsRef<Path>,
    sheet_names: Option<&[&str]>,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<Schema> {
    let mut workbook = open_workbook_auto(path)?;

    let sheets: Vec<String> = match sheet_names {
        Some(names) => names.iter().map(|s| s.to_string()).collect(),
        None => workbook.sheet_names().to_vec(),
    };
    if sheets.is_empty() {
        return Err(IngestionError::SchemaMismatch {
            message: "workbook has no sheets".to_string(),
        });
    }

    // Infer from the first selected sheet only (header schema assumed consistent).
    let sheet = &sheets[0];
    let range = workbook.worksheet_range(sheet)?;
    infer_schema_from_sheet_range(sheet, &range, header_row_index, skip_footer_rows)
        .map_err(|e| wrap_schema_err_with_sheet(sheet, e))
}

fn ingest_sheet_range(
    sheet: &str,
    range: &calamine::Range<Data>,
    schema: &Schema,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<Vec<Vec<Value>>> {
    let (header_row_idx, col_idxs, header_cells) = match header_row_index {
        None => build_header_projection(range, schema),
        Some(idx) => header_projection_at(range, schema, idx),
    }
    .map_err(|e| wrap_schema_err_with_sheet(sheet, e))?;

    // Drop footer rows before parsing so a non-numeric footer is not a type error.
    let data_rows: Vec<(usize, &[Data])> = range
        .rows()
        .enumerate()
        .filter(|(idx0, _)| *idx0 > header_row_idx)
        .collect();
    if skip_footer_rows > data_rows.len() {
        return Err(wrap_schema_err_with_sheet(
            sheet,
            IngestionError::SchemaMismatch {
                message: format!(
                    "skip_footer_rows ({skip_footer_rows}) exceeds data row count ({})",
                    data_rows.len()
                ),
            },
        ));
    }
    let keep = data_rows.len() - skip_footer_rows;

    // Use header_cells only to avoid unused warning in some feature builds.
    let _ = header_cells;
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(keep);
    for (idx0, row) in data_rows.into_iter().take(keep) {
        // Report 1-based row number (Excel-like).
        let user_row = idx0 + 1;

        let mut out_row: Vec<Value> = Vec::with_capacity(schema.fields.len());
        for (field, &col_idx) in schema.fields.iter().zip(col_idxs.iter()) {
            let cell = row.get(col_idx).unwrap_or(&Data::Empty);
            let col_label = format!("{sheet}:{name}", name = field.name);
            out_row.push(convert_cell(user_row, &col_label, &field.data_type, cell)?);
        }
        rows.push(out_row);
    }
    Ok(rows)
}

fn infer_schema_from_sheet_range(
    sheet: &str,
    range: &calamine::Range<Data>,
    header_row_index: Option<usize>,
    skip_footer_rows: usize,
) -> IngestionResult<Schema> {
    let (header_row_idx, header_cells) = match header_row_index {
        None => find_header_row(range)?,
        Some(idx) => header_cells_at(range, idx)?,
    };

    // Initialize per-column inference state.
    let mut states: Vec<InferState> = vec![InferState::Unknown; header_cells.len()];

    let data_rows: Vec<_> = range
        .rows()
        .enumerate()
        .filter(|(idx0, _)| *idx0 > header_row_idx)
        .map(|(_, row)| row)
        .collect();
    if skip_footer_rows > data_rows.len() {
        return Err(IngestionError::SchemaMismatch {
            message: format!(
                "skip_footer_rows ({skip_footer_rows}) exceeds data row count ({})",
                data_rows.len()
            ),
        });
    }
    let keep = data_rows.len() - skip_footer_rows;
    for row in data_rows.into_iter().take(keep) {
        for (col_idx, cell) in row.iter().enumerate() {
            if col_idx >= states.len() {
                break;
            }
            states[col_idx].observe(cell);
        }
    }

    let mut fields = Vec::with_capacity(header_cells.len());
    for (name, st) in header_cells.into_iter().zip(states) {
        let name = name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        fields.push(crate::types::Field::new(name, st.finish_type()));
    }

    if fields.is_empty() {
        return Err(IngestionError::SchemaMismatch {
            message: format!("sheet '{sheet}': no header columns found"),
        });
    }

    Ok(Schema::new(fields))
}

fn find_header_row(range: &calamine::Range<Data>) -> IngestionResult<(usize, Vec<String>)> {
    for (idx0, row) in range.rows().enumerate() {
        let non_empty = row.iter().any(|c| !matches!(c, Data::Empty));
        if non_empty {
            let header_cells = row.iter().map(cell_to_header_string).collect::<Vec<_>>();
            return Ok((idx0, header_cells));
        }
    }
    Err(IngestionError::SchemaMismatch {
        message: "sheet has no non-empty rows (no header row found)".to_string(),
    })
}

#[derive(Debug, Clone, Copy)]
enum InferState {
    Unknown,
    Bool,
    Int,
    Float,
    Utf8,
}

impl InferState {
    fn observe(&mut self, c: &Data) {
        if matches!(c, Data::Empty) {
            return;
        }

        let next = match c {
            Data::Bool(_) => InferState::Bool,
            Data::Int(_) => InferState::Int,
            Data::Float(f) => {
                if f.fract() == 0.0 {
                    InferState::Int
                } else {
                    InferState::Float
                }
            }
            // Dates/durations/errors/strings: treat as strings.
            _ => InferState::Utf8,
        };

        *self = match (*self, next) {
            (InferState::Unknown, x) => x,
            (InferState::Utf8, _) => InferState::Utf8,
            (_, InferState::Utf8) => InferState::Utf8,
            (InferState::Bool, InferState::Bool) => InferState::Bool,
            (InferState::Int, InferState::Int) => InferState::Int,
            (InferState::Float, InferState::Float) => InferState::Float,
            (InferState::Int, InferState::Float) | (InferState::Float, InferState::Int) => {
                InferState::Float
            }
            // Any other mixing falls back to Utf8.
            _ => InferState::Utf8,
        };
    }

    fn finish_type(self) -> DataType {
        match self {
            InferState::Bool => DataType::Bool,
            InferState::Int => DataType::Int64,
            InferState::Float => DataType::Float64,
            InferState::Utf8 | InferState::Unknown => DataType::Utf8,
        }
    }
}

fn wrap_schema_err_with_sheet(sheet: &str, err: IngestionError) -> IngestionError {
    match err {
        IngestionError::SchemaMismatch { message } => IngestionError::SchemaMismatch {
            message: format!("sheet '{sheet}': {message}"),
        },
        other => other,
    }
}

fn build_header_projection(
    range: &calamine::Range<Data>,
    schema: &Schema,
) -> IngestionResult<(usize, Vec<usize>, Vec<String>)> {
    let mut header_row_idx: Option<usize> = None;
    let mut header_cells: Option<Vec<String>> = None;

    for (idx0, row) in range.rows().enumerate() {
        let non_empty = row.iter().any(|c| !matches!(c, Data::Empty));
        if non_empty {
            header_row_idx = Some(idx0);
            header_cells = Some(row.iter().map(cell_to_header_string).collect());
            break;
        }
    }

    let header_row_idx = header_row_idx.ok_or_else(|| IngestionError::SchemaMismatch {
        message: "sheet has no non-empty rows (no header row found)".to_string(),
    })?;
    let header_cells = header_cells.unwrap_or_default();

    // Build a projection of schema field -> column index by searching header_cells.
    let mut col_idxs: Vec<usize> = Vec::with_capacity(schema.fields.len());
    for f in &schema.fields {
        match header_cells.iter().position(|h| h.trim() == f.name) {
            Some(idx) => col_idxs.push(idx),
            None => {
                return Err(IngestionError::SchemaMismatch {
                    message: format!(
                        "missing required column '{}'. headers={:?}",
                        f.name, header_cells
                    ),
                });
            }
        }
    }

    Ok((header_row_idx, col_idxs, header_cells))
}

fn header_cells_at(
    range: &calamine::Range<Data>,
    header_row_index: usize,
) -> IngestionResult<(usize, Vec<String>)> {
    let row = range
        .rows()
        .nth(header_row_index)
        .ok_or_else(|| IngestionError::SchemaMismatch {
            message: format!(
                "header_row_index {header_row_index} is past the end of the sheet ({} row(s))",
                range.rows().count()
            ),
        })?;
    let header_cells = row.iter().map(cell_to_header_string).collect();
    Ok((header_row_index, header_cells))
}

fn header_projection_at(
    range: &calamine::Range<Data>,
    schema: &Schema,
    header_row_index: usize,
) -> IngestionResult<(usize, Vec<usize>, Vec<String>)> {
    let (header_row_idx, header_cells) = header_cells_at(range, header_row_index)?;
    let mut col_idxs: Vec<usize> = Vec::with_capacity(schema.fields.len());
    for f in &schema.fields {
        match header_cells.iter().position(|h| h.trim() == f.name) {
            Some(idx) => col_idxs.push(idx),
            None => {
                return Err(IngestionError::SchemaMismatch {
                    message: format!(
                        "missing required column '{}'. headers={:?}",
                        f.name, header_cells
                    ),
                });
            }
        }
    }
    Ok((header_row_idx, col_idxs, header_cells))
}

fn cell_to_header_string(c: &Data) -> String {
    match c {
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => {
            if f.fract() == 0.0 {
                (*f as i64).to_string()
            } else {
                f.to_string()
            }
        }
        Data::Bool(b) => b.to_string(),
        Data::DateTime(f) => f.to_string(),
        Data::DateTimeIso(s) => s.clone(),
        Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("{e:?}"),
        Data::Empty => "".to_string(),
    }
}

fn convert_cell(
    row: usize,
    column: &str,
    data_type: &DataType,
    c: &Data,
) -> IngestionResult<Value> {
    if matches!(c, Data::Empty) {
        return Ok(Value::Null);
    }

    match data_type {
        DataType::Utf8 => Ok(Value::Utf8(cell_to_string(c))),
        DataType::Bool => parse_bool_cell(row, column, c).map(Value::Bool),
        DataType::Int64 => parse_i64_cell(row, column, c).map(Value::Int64),
        DataType::Float64 => parse_f64_cell(row, column, c).map(Value::Float64),
        DataType::Date => parse_date_cell(row, column, c),
    }
}

fn parse_date_cell(row: usize, column: &str, c: &Data) -> IngestionResult<Value> {
    let days = match c {
        Data::DateTime(dt) => {
            let (year, month, day, _, _, _, _) = dt.to_ymd_hms_milli();
            ymd_to_unix_days(year as i32, month as u32, day as u32).ok_or_else(|| {
                IngestionError::ParseError {
                    row,
                    column: column.to_string(),
                    raw: c.to_string(),
                    message: "excel datetime is outside the date range".to_string(),
                }
            })?
        }
        Data::DateTimeIso(s) | Data::String(s) => {
            let date = s.trim().split('T').next().unwrap_or(s.trim());
            parse_iso_date(date).ok_or_else(|| IngestionError::ParseError {
                row,
                column: column.to_string(),
                raw: s.clone(),
                message: "expected date YYYY-MM-DD".to_string(),
            })?
        }
        Data::Int(i) => {
            excel_serial_to_unix_days(*i as f64).ok_or_else(|| IngestionError::ParseError {
                row,
                column: column.to_string(),
                raw: i.to_string(),
                message: "excel serial is outside the date range".to_string(),
            })?
        }
        Data::Float(f) => {
            excel_serial_to_unix_days(*f).ok_or_else(|| IngestionError::ParseError {
                row,
                column: column.to_string(),
                raw: f.to_string(),
                message: "excel serial is outside the date range".to_string(),
            })?
        }
        _ => {
            return Err(IngestionError::ParseError {
                row,
                column: column.to_string(),
                raw: c.to_string(),
                message: "expected date".to_string(),
            });
        }
    };
    Ok(Value::Date(days))
}

fn excel_serial_to_unix_days(serial: f64) -> Option<i32> {
    if !serial.is_finite() {
        return None;
    }
    // Excel's day 0 is 1899-12-30 (the 1900 leap-year bug included).
    let days = serial.floor() as i64 - 25569;
    i32::try_from(days).ok()
}

fn cell_to_string(c: &Data) -> String {
    match c {
        Data::String(s) => s.clone(),
        _ => c.to_string(),
    }
}

fn parse_bool_cell(row: usize, column: &str, c: &Data) -> IngestionResult<bool> {
    match c {
        Data::Bool(b) => Ok(*b),
        Data::Int(i) => Ok(*i != 0),
        Data::Float(f) => Ok(*f != 0.0),
        Data::String(s) => parse_bool_str(s).map_err(|message| IngestionError::ParseError {
            row,
            column: column.to_string(),
            raw: s.clone(),
            message,
        }),
        _ => Err(IngestionError::ParseError {
            row,
            column: column.to_string(),
            raw: c.to_string(),
            message: "expected bool".to_string(),
        }),
    }
}

fn parse_bool_str(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "t" | "1" | "yes" | "y" => Ok(true),
        "false" | "f" | "0" | "no" | "n" => Ok(false),
        _ => Err("expected bool (true/false/1/0/yes/no)".to_string()),
    }
}

fn parse_i64_cell(row: usize, column: &str, c: &Data) -> IngestionResult<i64> {
    match c {
        Data::Int(i) => Ok(*i),
        Data::Float(f) => {
            if f.fract() == 0.0 {
                Ok(*f as i64)
            } else {
                Err(IngestionError::ParseError {
                    row,
                    column: column.to_string(),
                    raw: c.to_string(),
                    message: "expected integer (got non-integer float)".to_string(),
                })
            }
        }
        Data::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|e| IngestionError::ParseError {
                row,
                column: column.to_string(),
                raw: s.clone(),
                message: e.to_string(),
            }),
        _ => Err(IngestionError::ParseError {
            row,
            column: column.to_string(),
            raw: c.to_string(),
            message: "expected integer".to_string(),
        }),
    }
}

fn parse_f64_cell(row: usize, column: &str, c: &Data) -> IngestionResult<f64> {
    match c {
        Data::Float(f) => Ok(*f),
        Data::Int(i) => Ok(*i as f64),
        Data::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|e| IngestionError::ParseError {
                row,
                column: column.to_string(),
                raw: s.clone(),
                message: e.to_string(),
            }),
        _ => Err(IngestionError::ParseError {
            row,
            column: column.to_string(),
            raw: c.to_string(),
            message: "expected number".to_string(),
        }),
    }
}
