//! Unified ingestion entrypoint.
//!
//! Most callers should use [`ingest_from_path`], which ingests a file into an in-memory
//! [`crate::types::DataSet`] using a provided [`crate::types::Schema`].
//!
//! - If [`IngestionOptions::format`] is `None`, the ingestion format is inferred from the file
//!   extension.
//! - If an [`super::observability::IngestionObserver`] is provided, success/failure/alerts are
//!   reported to it.

use std::error::Error as StdError;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{IngestionError, IngestionResult};
use crate::types::{DataSet, Schema, Value};

use super::observability::{
    IngestionContext, IngestionObserver, IngestionSeverity, IngestionStats,
};
use super::polars_bridge::{infer_schema_from_dataframe_lossy, polars_error_to_ingestion};
use super::watermark::{
    apply_watermark_after_ingest, max_value_in_column, validate_watermark_config,
};
use super::{csv, excel, json, parquet, xml};
use polars::prelude::*;

/// Supported ingestion formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestionFormat {
    /// Comma-separated values.
    Csv,
    /// JSON array-of-objects or NDJSON.
    Json,
    /// Apache Parquet.
    Parquet,
    /// Spreadsheet/workbook formats (feature-gated behind `excel`).
    Excel,
    /// Row-oriented `<rdp_records>` XML (see [`super::xml`]).
    Xml,
}

impl IngestionFormat {
    /// Parse an ingestion format from a file extension (case-insensitive).
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "csv" => Some(Self::Csv),
            "json" | "ndjson" => Some(Self::Json),
            "parquet" | "pq" => Some(Self::Parquet),
            "xlsx" | "xls" | "xlsm" | "xlsb" | "ods" => Some(Self::Excel),
            "xml" => Some(Self::Xml),
            _ => None,
        }
    }
}

/// How to choose sheet(s) when ingesting an Excel workbook.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExcelSheetSelection {
    /// Ingest the first sheet (default).
    #[default]
    First,
    /// Ingest a single named sheet.
    Sheet(String),
    /// Ingest all sheets and concatenate rows.
    AllSheets,
    /// Ingest only the listed sheets (in order) and concatenate rows.
    Sheets(Vec<String>),
}

/// Options controlling unified ingestion behavior.
///
/// Use [`Default`] for common cases.
#[derive(Clone)]
pub struct IngestionOptions {
    /// If `None`, auto-detect format from file extension.
    pub format: Option<IngestionFormat>,
    /// Excel-specific options.
    pub excel_sheet_selection: ExcelSheetSelection,
    /// Optional observer for logging/alerts.
    pub observer: Option<Arc<dyn IngestionObserver>>,
    /// Severity threshold at which `on_alert` is invoked.
    pub alert_at_or_above: IngestionSeverity,
    /// Column name for incremental / high-water filtering (must be used with
    /// [`Self::watermark_exclusive_above`]).
    pub watermark_column: Option<String>,
    /// Keep only rows where `watermark_column` is **strictly greater than** this value (same
    /// [`crate::types::DataType`] as the column). Applied after ingest for file and DB sources.
    pub watermark_exclusive_above: Option<Value>,
    /// After ingest (and watermark filter), keep at most this many rows from the start of the
    /// dataset. **`None`** = no limit. Pipeline `sources.options.max_rows` maps here.
    pub max_rows: Option<usize>,
    /// 0-based index of the header row for CSV and Excel. `None` keeps the format default:
    /// CSV uses row 0, and Excel uses the first non-empty row. `Some(0)` is the first row.
    /// Ignored for formats that have no header row; a `Some` value on those formats is an error.
    pub header_row_index: Option<usize>,
    /// Data rows to drop from the end of each file (or each Excel sheet) before typed parsing
    /// for CSV and Excel, and after reading for other formats. `0` drops nothing.
    pub skip_footer_rows: usize,
}

impl fmt::Debug for IngestionOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IngestionOptions")
            .field("format", &self.format)
            .field("excel_sheet_selection", &self.excel_sheet_selection)
            .field("observer_set", &self.observer.is_some())
            .field("alert_at_or_above", &self.alert_at_or_above)
            .field("watermark_column", &self.watermark_column)
            .field("watermark_exclusive_above", &self.watermark_exclusive_above)
            .field("max_rows", &self.max_rows)
            .field("header_row_index", &self.header_row_index)
            .field("skip_footer_rows", &self.skip_footer_rows)
            .finish()
    }
}

impl Default for IngestionOptions {
    fn default() -> Self {
        Self {
            format: None,
            excel_sheet_selection: ExcelSheetSelection::default(),
            observer: None,
            alert_at_or_above: IngestionSeverity::Critical,
            watermark_column: None,
            watermark_exclusive_above: None,
            max_rows: None,
            header_row_index: None,
            skip_footer_rows: 0,
        }
    }
}

/// Truncate a dataset to at most `max` rows (no-op when `max` is zero).
fn truncate_dataset_rows(mut ds: DataSet, max: usize) -> DataSet {
    if max == 0 {
        return ds;
    }
    if ds.row_count() > max {
        ds.rows.truncate(max);
    }
    ds
}

fn apply_max_rows(ds: DataSet, max_rows: Option<usize>) -> DataSet {
    match max_rows {
        Some(max) if max > 0 => truncate_dataset_rows(ds, max),
        _ => ds,
    }
}

/// Unified ingestion entry point for path-based sources.
///
/// - If `options.format` is `None`, format is inferred from the file extension.
/// - Use `options.excel_sheet_selection` for Excel multi-tab behavior.
///
/// When an observer is configured, this function reports:
///
/// - `on_success` on success, with row count stats
/// - `on_failure` on failure, with a computed severity
/// - `on_alert` on failure when the computed severity is >= `options.alert_at_or_above`
///
/// # Examples
///
/// ## CSV (auto-detect by extension)
///
/// ```no_run
/// use rust_data_processing::ingestion::{ingest_from_path, IngestionOptions};
/// use rust_data_processing::types::{DataType, Field, Schema};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// let schema = Schema::new(vec![
///     Field::new("id", DataType::Int64),
///     Field::new("name", DataType::Utf8),
/// ]);
///
/// // Uses `.csv` to select CSV ingestion.
/// let ds = ingest_from_path("people.csv", &schema, &IngestionOptions::default())?;
/// println!("rows={}", ds.row_count());
/// # Ok(())
/// # }
/// ```
///
/// ## JSON (auto-detect by extension, with nested field paths)
///
/// ```no_run
/// use rust_data_processing::ingestion::{ingest_from_path, IngestionOptions};
/// use rust_data_processing::types::{DataType, Field, Schema};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// // JSON supports nested field access via dot paths.
/// let schema = Schema::new(vec![
///     Field::new("id", DataType::Int64),
///     Field::new("user.name", DataType::Utf8),
/// ]);
///
/// let ds = ingest_from_path("events.json", &schema, &IngestionOptions::default())?;
/// println!("rows={}", ds.row_count());
/// # Ok(())
/// # }
/// ```
///
/// ## Parquet (auto-detect by extension)
///
/// ```no_run
/// use rust_data_processing::ingestion::{ingest_from_path, IngestionOptions};
/// use rust_data_processing::types::{DataType, Field, Schema};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// let schema = Schema::new(vec![
///     Field::new("id", DataType::Int64),
///     Field::new("active", DataType::Bool),
/// ]);
///
/// let ds = ingest_from_path("data.parquet", &schema, &IngestionOptions::default())?;
/// println!("rows={}", ds.row_count());
/// # Ok(())
/// # }
/// ```
///
/// ## Force a format explicitly (override extension inference)
///
/// ```no_run
/// use rust_data_processing::ingestion::{ingest_from_path, IngestionFormat, IngestionOptions};
/// use rust_data_processing::types::{DataType, Field, Schema};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// let schema = Schema::new(vec![Field::new("id", DataType::Int64)]);
///
/// let opts = IngestionOptions {
///     format: Some(IngestionFormat::Csv),
///     ..Default::default()
/// };
///
/// // Useful when a file has no extension or you want to override inference.
/// let ds = ingest_from_path("input_without_extension", &schema, &opts)?;
/// println!("rows={}", ds.row_count());
/// # Ok(())
/// # }
/// ```
///
/// ## Observability (stderr logging + alert threshold)
///
/// ```no_run
/// use std::sync::Arc;
///
/// use rust_data_processing::ingestion::{
///     ingest_from_path, IngestionOptions, IngestionSeverity, StdErrObserver,
/// };
/// use rust_data_processing::types::{DataType, Field, Schema};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// let schema = Schema::new(vec![Field::new("id", DataType::Int64)]);
///
/// let opts = IngestionOptions {
///     observer: Some(Arc::new(StdErrObserver::default())),
///     alert_at_or_above: IngestionSeverity::Critical,
///     ..Default::default()
/// };
///
/// // Missing files are treated as Critical and will trigger `on_alert` at this threshold.
/// let _err = ingest_from_path("does_not_exist.csv", &schema, &opts).unwrap_err();
/// # Ok(())
/// # }
/// ```
///
/// ## Incremental load (high-watermark on files)
///
/// Set [`IngestionOptions::watermark_column`] and [`IngestionOptions::watermark_exclusive_above`]
/// to keep only rows where the watermark column is **strictly greater** than the floor value.
/// Nulls in that column are dropped. The same options apply to
/// [`ingest_from_db`](crate::ingestion::ingest_from_db) when the **`db_connectorx`** Cargo feature
/// is enabled (filter runs after the query result is loaded).
///
/// ```no_run
/// use rust_data_processing::ingestion::{ingest_from_path, IngestionOptions};
/// use rust_data_processing::types::{DataType, Field, Schema, Value};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// let schema = Schema::new(vec![
///     Field::new("id", DataType::Int64),
///     Field::new("ts", DataType::Int64),
/// ]);
/// let opts = IngestionOptions {
///     watermark_column: Some("ts".to_string()),
///     watermark_exclusive_above: Some(Value::Int64(100)),
///     ..Default::default()
/// };
/// let ds = ingest_from_path("tests/fixtures/watermark_events.csv", &schema, &opts)?;
/// assert_eq!(ds.row_count(), 2);
/// # Ok(())
/// # }
/// ```
///
/// ## Excel
///
/// Example. Marked `no_run` so it is **compiled** by doctests
/// (no "not tested" banner), but not executed (it expects a real `workbook.xlsx` file).
///
/// ```no_run
/// use rust_data_processing::ingestion::{
///     ingest_from_path, ExcelSheetSelection, IngestionFormat, IngestionOptions,
/// };
/// use rust_data_processing::types::{DataType, Field, Schema};
///
/// # fn main() -> Result<(), rust_data_processing::IngestionError> {
/// let schema = Schema::new(vec![
///     Field::new("id", DataType::Int64),
///     Field::new("name", DataType::Utf8),
/// ]);
///
/// let opts = IngestionOptions {
///     format: Some(IngestionFormat::Excel),
///     excel_sheet_selection: ExcelSheetSelection::Sheet("Sheet1".to_string()),
///     ..Default::default()
/// };
///
/// let ds = ingest_from_path("workbook.xlsx", &schema, &opts)?;
/// println!("rows={}", ds.row_count());
/// # Ok(())
/// # }
/// ```
pub fn ingest_from_path(
    path: impl AsRef<Path>,
    schema: &Schema,
    options: &IngestionOptions,
) -> IngestionResult<DataSet> {
    validate_watermark_config(schema, options)?;

    let path = path.as_ref();
    let fmt = match options.format {
        Some(f) => f,
        None => infer_format_from_path(path)?,
    };

    let ctx = IngestionContext {
        path: path.to_path_buf(),
        format: fmt,
    };

    let result = (|| {
        if options.header_row_index.is_some()
            && !matches!(fmt, IngestionFormat::Csv | IngestionFormat::Excel)
        {
            return Err(IngestionError::SchemaMismatch {
                message: "header_row_index applies to CSV and Excel ingest only".to_string(),
            });
        }
        match fmt {
            IngestionFormat::Csv => csv::ingest_csv_from_path_with_layout(
                path,
                schema,
                options.header_row_index,
                options.skip_footer_rows,
            ),
            IngestionFormat::Json => json::ingest_json_from_path(path, schema)
                .and_then(|ds| apply_skip_footer(ds, options.skip_footer_rows)),
            IngestionFormat::Parquet => parquet::ingest_parquet_from_path(path, schema)
                .and_then(|ds| apply_skip_footer(ds, options.skip_footer_rows)),
            IngestionFormat::Excel => ingest_excel_dispatch(path, schema, options),
            IngestionFormat::Xml => xml::ingest_xml_from_path(path, schema)
                .and_then(|ds| apply_skip_footer(ds, options.skip_footer_rows)),
        }
    })();

    let result = result
        .and_then(|ds| apply_watermark_after_ingest(ds, schema, options))
        .map(|ds| apply_max_rows(ds, options.max_rows));

    if let Some(obs) = options.observer.as_ref() {
        match &result {
            Ok(ds) => obs.on_success(
                &ctx,
                IngestionStats {
                    rows: ds.row_count(),
                },
            ),
            Err(e) => {
                let sev = severity_for_error(e);
                obs.on_failure(&ctx, sev, e);
                if sev >= options.alert_at_or_above {
                    obs.on_alert(&ctx, sev, e);
                }
            }
        }
    }

    result
}

/// Per-file [`IngestionOptions`] with watermark fields cleared so each file is loaded in full; the
/// caller applies [`apply_watermark_after_ingest`] once over the concatenated batch.
fn options_without_watermark(options: &IngestionOptions) -> IngestionOptions {
    let mut o = options.clone();
    o.watermark_column = None;
    o.watermark_exclusive_above = None;
    o
}

/// Metadata from [`ingest_from_ordered_paths`]: which paths were read, the last path in that
/// sequence, and (when incremental watermark options are set) the maximum value in the watermark
/// column **after** the batch filter — useful for checkpointing the next run.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderedBatchIngestMetadata {
    /// Files ingested, in the order given.
    pub paths: Vec<PathBuf>,
    /// Last entry in [`Self::paths`] (typical append-only batch cursor).
    pub last_path: Option<PathBuf>,
    /// Maximum of the watermark column over non-null cells in the output dataset, when watermark
    /// options were set; otherwise `None`.
    pub max_watermark_value: Option<Value>,
}

/// Ingest many files **in order**, concatenate rows into one [`DataSet`], then apply the watermark
/// filter **once** (if configured).
///
/// Semantics: the high-water filter applies to the **combined** rows, not per file. For each path,
/// this calls [`ingest_from_path`] with watermark options temporarily cleared so observers see
/// full per-file loads; the batch watermark runs after concatenation.
pub fn ingest_from_ordered_paths<P: AsRef<Path>>(
    paths: &[P],
    schema: &Schema,
    options: &IngestionOptions,
) -> IngestionResult<(DataSet, OrderedBatchIngestMetadata)> {
    validate_watermark_config(schema, options)?;
    if paths.is_empty() {
        return Err(IngestionError::SchemaMismatch {
            message: "ingest_from_ordered_paths: empty path list".to_string(),
        });
    }

    let path_bufs: Vec<PathBuf> = paths.iter().map(|p| p.as_ref().to_path_buf()).collect();
    let per_file_opts = options_without_watermark(options);

    let mut all_rows: Vec<Vec<Value>> = Vec::new();
    for p in &path_bufs {
        let ds = ingest_from_path(p, schema, &per_file_opts)?;
        all_rows.extend(ds.rows);
    }

    let mut ds = DataSet::new(schema.clone(), all_rows);
    ds = apply_watermark_after_ingest(ds, schema, options)?;
    ds = apply_max_rows(ds, options.max_rows);

    let max_watermark_value = match &options.watermark_column {
        Some(col) => max_value_in_column(&ds, schema, col),
        None => None,
    };

    let last_path = path_bufs.last().cloned();
    let meta = OrderedBatchIngestMetadata {
        paths: path_bufs,
        last_path,
        max_watermark_value,
    };

    Ok((ds, meta))
}

/// Infer a [`Schema`] for an input file.
///
/// This is intended for quick exploration and benchmarking when callers don't have a schema yet.
/// It uses a **best-effort** mapping into `DataType::{Int64, Float64, Bool, Utf8}`.
///
/// Notes:
/// - For JSON, nested fields are inferred only at the **top level** (no dot-path expansion).
/// - For Excel, inference uses a scan-based heuristic.
pub fn infer_schema_from_path(
    path: impl AsRef<Path>,
    options: &IngestionOptions,
) -> IngestionResult<Schema> {
    let path = path.as_ref();
    let fmt = match options.format {
        Some(f) => f,
        None => infer_format_from_path(path)?,
    };

    match fmt {
        IngestionFormat::Csv => {
            if options.header_row_index.unwrap_or(0) == 0 && options.skip_footer_rows == 0 {
                let df = LazyCsvReader::new(path.to_string_lossy().as_ref().into())
                    .with_has_header(true)
                    .finish()
                    .map_err(|e| polars_error_to_ingestion("failed to read csv with polars", e))?
                    .collect()
                    .map_err(|e| {
                        polars_error_to_ingestion("failed to collect csv with polars", e)
                    })?;
                infer_schema_from_dataframe_lossy(&df)
            } else {
                csv::infer_csv_schema_with_layout(
                    path,
                    options.header_row_index,
                    options.skip_footer_rows,
                )
            }
        }
        IngestionFormat::Json => {
            use std::fs::File;

            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            let json_format = if ext.eq_ignore_ascii_case("ndjson") {
                JsonFormat::JsonLines
            } else {
                JsonFormat::Json
            };

            let file = File::open(path)?;
            let df = JsonReader::new(file)
                .with_json_format(json_format)
                .finish()
                .map_err(|e| polars_error_to_ingestion("failed to read json with polars", e))?;
            infer_schema_from_dataframe_lossy(&df)
        }
        IngestionFormat::Parquet => {
            let df = LazyFrame::scan_parquet(
                path.to_string_lossy().as_ref().into(),
                ScanArgsParquet::default(),
            )
            .map_err(|e| polars_error_to_ingestion("failed to read parquet with polars", e))?
            .collect()
            .map_err(|e| polars_error_to_ingestion("failed to collect parquet with polars", e))?;
            infer_schema_from_dataframe_lossy(&df)
        }
        IngestionFormat::Excel => infer_excel_schema_dispatch(path, options),
        IngestionFormat::Xml => Err(IngestionError::SchemaMismatch {
            message: "infer_schema_from_path is not supported for XML; provide an explicit Schema"
                .to_string(),
        }),
    }
}

/// Convenience wrapper: infer schema and then ingest.
pub fn ingest_from_path_infer(
    path: impl AsRef<Path>,
    options: &IngestionOptions,
) -> IngestionResult<DataSet> {
    let schema = infer_schema_from_path(path.as_ref(), options)?;
    ingest_from_path(path, &schema, options)
}

fn severity_for_error(e: &IngestionError) -> IngestionSeverity {
    match e {
        IngestionError::Io(_) => IngestionSeverity::Critical,
        IngestionError::Parquet(err) => {
            // Best-effort: parquet errors often wrap IO, but not always in a structured way.
            // If we can detect IO in the source chain, treat it as Critical.
            if error_chain_contains_io(err) {
                IngestionSeverity::Critical
            } else {
                IngestionSeverity::Error
            }
        }
        IngestionError::Csv(err) => match err.kind() {
            ::csv::ErrorKind::Io(_) => IngestionSeverity::Critical,
            _ => IngestionSeverity::Error,
        },
        #[cfg(feature = "excel")]
        IngestionError::Excel(_) => IngestionSeverity::Error,
        IngestionError::Engine { source, .. } => {
            if error_chain_contains_io(source.as_ref()) {
                IngestionSeverity::Critical
            } else {
                IngestionSeverity::Error
            }
        }
        IngestionError::SchemaMismatch { .. } => IngestionSeverity::Error,
        IngestionError::ParseError { .. } => IngestionSeverity::Error,
    }
}

fn error_chain_contains_io(e: &(dyn StdError + 'static)) -> bool {
    let mut cur: Option<&(dyn StdError + 'static)> = Some(e);
    while let Some(err) = cur {
        if err.is::<std::io::Error>() {
            return true;
        }
        cur = err.source();
    }
    false
}

fn infer_format_from_path(path: &Path) -> IngestionResult<IngestionFormat> {
    let ext = path.extension().and_then(|s| s.to_str()).ok_or_else(|| {
        IngestionError::SchemaMismatch {
            message: format!(
                "cannot infer format: path has no extension ({})",
                path.display()
            ),
        }
    })?;

    IngestionFormat::from_extension(ext).ok_or_else(|| IngestionError::SchemaMismatch {
        message: format!(
            "cannot infer format from extension '{ext}' for path ({})",
            path.display()
        ),
    })
}

fn apply_skip_footer(mut ds: DataSet, skip_footer_rows: usize) -> IngestionResult<DataSet> {
    if skip_footer_rows == 0 {
        return Ok(ds);
    }
    if skip_footer_rows > ds.rows.len() {
        return Err(IngestionError::SchemaMismatch {
            message: format!(
                "skip_footer_rows ({skip_footer_rows}) exceeds data row count ({})",
                ds.rows.len()
            ),
        });
    }
    let keep = ds.rows.len() - skip_footer_rows;
    ds.rows.truncate(keep);
    Ok(ds)
}

fn ingest_excel_dispatch(
    path: &Path,
    schema: &Schema,
    options: &IngestionOptions,
) -> IngestionResult<DataSet> {
    let header = options.header_row_index;
    let footer = options.skip_footer_rows;
    match &options.excel_sheet_selection {
        ExcelSheetSelection::First => {
            excel::ingest_excel_from_path_with_layout(path, None, schema, header, footer)
        }
        ExcelSheetSelection::Sheet(name) => excel::ingest_excel_from_path_with_layout(
            path,
            Some(name.as_str()),
            schema,
            header,
            footer,
        ),
        ExcelSheetSelection::AllSheets => {
            excel::ingest_excel_workbook_from_path_with_layout(path, None, schema, header, footer)
        }
        ExcelSheetSelection::Sheets(names) => {
            let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            excel::ingest_excel_workbook_from_path_with_layout(
                path,
                Some(refs.as_slice()),
                schema,
                header,
                footer,
            )
        }
    }
}

fn infer_excel_schema_dispatch(path: &Path, options: &IngestionOptions) -> IngestionResult<Schema> {
    let header = options.header_row_index;
    let footer = options.skip_footer_rows;
    match &options.excel_sheet_selection {
        ExcelSheetSelection::First => {
            excel::infer_excel_schema_from_path_with_layout(path, None, header, footer)
        }
        ExcelSheetSelection::Sheet(name) => excel::infer_excel_schema_from_path_with_layout(
            path,
            Some(name.as_str()),
            header,
            footer,
        ),
        ExcelSheetSelection::AllSheets => {
            excel::infer_excel_schema_workbook_from_path_with_layout(path, None, header, footer)
        }
        ExcelSheetSelection::Sheets(names) => {
            let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            excel::infer_excel_schema_workbook_from_path_with_layout(
                path,
                Some(refs.as_slice()),
                header,
                footer,
            )
        }
    }
}

/// Convenience helper for callers that want an owned request object.
///
/// This can be useful if you want to enqueue ingestion work in a job system.
#[derive(Clone)]
pub struct IngestionRequest {
    /// Path to the input file.
    pub path: PathBuf,
    /// Schema to validate/parse values into.
    pub schema: Schema,
    /// Options controlling ingestion.
    pub options: IngestionOptions,
}

impl fmt::Debug for IngestionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IngestionRequest")
            .field("path", &self.path)
            .field("schema_fields", &self.schema.fields.len())
            .field("options", &self.options)
            .finish()
    }
}

impl IngestionRequest {
    /// Execute the request by calling [`ingest_from_path`].
    pub fn run(&self) -> IngestionResult<DataSet> {
        ingest_from_path(&self.path, &self.schema, &self.options)
    }
}

/// Write an in-memory [`DataSet`] to a single Parquet file using Polars.
///
/// Intended for JVM / Spark bridges that prefer reading Parquet from disk over large JSON payloads.
pub fn export_dataset_to_xml(path: &Path, ds: &DataSet) -> IngestionResult<()> {
    xml::export_dataset_to_xml(path, ds)
}

/// Write an in-memory [`DataSet`] to a single Parquet file using Polars.
pub fn export_dataset_to_parquet(path: &Path, ds: &DataSet) -> IngestionResult<()> {
    use super::polars_bridge::{dataset_to_dataframe, polars_error_to_ingestion};
    use std::fs::File;

    let mut df = dataset_to_dataframe(ds)?;
    let mut file = File::create(path)?;
    ParquetWriter::new(&mut file)
        .finish(&mut df)
        .map_err(|e| polars_error_to_ingestion("write parquet from DataSet", e))?;
    Ok(())
}

/// Write an in-memory [`DataSet`] to a single Arrow IPC **file** using Polars (for JVM / Arrow
/// bridges that prefer IPC over large JSON `DataSet` payloads).
pub fn export_dataset_to_arrow_ipc(path: &Path, ds: &DataSet) -> IngestionResult<()> {
    use super::polars_bridge::{dataset_to_dataframe, polars_error_to_ingestion};
    use std::fs::File;

    let mut df = dataset_to_dataframe(ds)?;
    let mut file = File::create(path)?;
    IpcWriter::new(&mut file)
        .finish(&mut df)
        .map_err(|e| polars_error_to_ingestion("write arrow ipc from DataSet", e))?;
    Ok(())
}
