//! Date parse, row dedupe, comparisons, and header/footer ingest.

use std::io::Write;

use rust_data_processing::ingestion::{ingest_from_path, IngestionOptions};
use rust_data_processing::pipeline::{DataFrame, DedupeKeep, Predicate};
use rust_data_processing::transform::{TransformSpec, TransformStep};
use rust_data_processing::types::{
    parse_iso_date, DataSet, DataType, Field, Schema, Value,
};

fn people() -> DataSet {
    DataSet::new(
        Schema::new(vec![
            Field::new("id", DataType::Int64),
            Field::new("name", DataType::Utf8),
            Field::new("day", DataType::Utf8),
        ]),
        vec![
            vec![
                Value::Int64(1),
                Value::Utf8("Ada".into()),
                Value::Utf8("2020-01-02".into()),
            ],
            vec![
                Value::Int64(1),
                Value::Utf8("Grace".into()),
                Value::Utf8("not-a-date".into()),
            ],
            vec![
                Value::Int64(2),
                Value::Utf8("Lin".into()),
                Value::Null,
            ],
            vec![
                Value::Int64(2),
                Value::Utf8("Ken".into()),
                Value::Utf8(" 2020-03-04 ".into()),
            ],
        ],
    )
}

#[test]
fn parse_date_keeps_matches_as_dates_and_holds_failures_aside() {
    let split = DataFrame::from_dataset(&people())
        .unwrap()
        .parse_date("day", "%Y-%m-%d")
        .unwrap();
    let parsed = split.matched.collect().unwrap();
    let held = split.held_aside.collect().unwrap();

    assert_eq!(parsed.schema.fields[2].data_type, DataType::Date);
    assert_eq!(parsed.row_count(), 2);
    assert_eq!(
        parsed.rows[0][2],
        Value::Date(parse_iso_date("2020-01-02").unwrap())
    );
    assert_eq!(
        parsed.rows[1][2],
        Value::Date(parse_iso_date("2020-03-04").unwrap())
    );

    assert_eq!(held.schema.fields[2].data_type, DataType::Utf8);
    assert_eq!(held.row_count(), 2);
    assert_eq!(held.rows[0][2], Value::Utf8("not-a-date".into()));
    assert_eq!(held.rows[1][2], Value::Null);
}

#[test]
fn dedupe_keeps_first_or_last_row_per_key() {
    let ds = people();
    let first = DataFrame::from_dataset(&ds)
        .unwrap()
        .dedupe(&["id"], DedupeKeep::First)
        .unwrap()
        .collect()
        .unwrap();
    assert_eq!(first.row_count(), 2);
    assert_eq!(first.rows[0][1], Value::Utf8("Ada".into()));
    assert_eq!(first.rows[1][1], Value::Utf8("Lin".into()));

    let last = DataFrame::from_dataset(&ds)
        .unwrap()
        .dedupe(&["id"], DedupeKeep::Last)
        .unwrap()
        .collect()
        .unwrap();
    assert_eq!(last.row_count(), 2);
    assert_eq!(last.rows[0][1], Value::Utf8("Grace".into()));
    assert_eq!(last.rows[1][1], Value::Utf8("Ken".into()));

    let spec = TransformSpec::new(ds.schema.clone()).with_step(TransformStep::Dedupe {
        columns: vec!["id".into()],
        keep: DedupeKeep::First,
    });
    let via_spec = spec.apply(&ds).unwrap();
    assert_eq!(via_spec.rows, first.rows);
}

#[test]
fn comparisons_split_failures_for_the_caller() {
    let ds = people();
    let split = DataFrame::from_dataset(&ds)
        .unwrap()
        .split_filter(Predicate::Gt {
            column: "id".into(),
            value: Value::Int64(1),
        })
        .unwrap();
    let matched = split.matched.collect().unwrap();
    let held = split.held_aside.collect().unwrap();
    assert!(matched.rows.iter().all(|r| r[0] == Value::Int64(2)));
    assert!(held.rows.iter().all(|r| r[0] == Value::Int64(1)));
    assert_eq!(matched.row_count() + held.row_count(), ds.row_count());

    let blanks = DataFrame::from_dataset(&ds)
        .unwrap()
        .split_filter(Predicate::IsBlank {
            column: "day".into(),
        })
        .unwrap();
    let blank_rows = blanks.matched.collect().unwrap();
    let present = blanks.held_aside.collect().unwrap();
    assert_eq!(blank_rows.row_count(), 1);
    assert_eq!(blank_rows.rows[0][2], Value::Null);
    assert_eq!(present.row_count(), 3);

    let not_blank = DataFrame::from_dataset(&ds)
        .unwrap()
        .filter(Predicate::NotNull {
            column: "day".into(),
        })
        .unwrap()
        .collect()
        .unwrap();
    assert_eq!(not_blank.row_count(), 3);
}

#[test]
fn csv_header_index_and_footer_skip() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!(
        "rdp-layout-{}.csv",
        std::process::id()
    ));
    {
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "title row").unwrap();
        writeln!(f, "id,name").unwrap();
        writeln!(f, "1,Ada").unwrap();
        writeln!(f, "2,Grace").unwrap();
        writeln!(f, "total,ignored").unwrap();
    }
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int64),
        Field::new("name", DataType::Utf8),
    ]);
    let opts = IngestionOptions {
        header_row_index: Some(1),
        skip_footer_rows: 1,
        ..IngestionOptions::default()
    };
    let ds = ingest_from_path(&path, &schema, &opts).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(ds.row_count(), 2);
    assert_eq!(ds.rows[0][0], Value::Int64(1));
    assert_eq!(ds.rows[0][1], Value::Utf8("Ada".into()));
    assert_eq!(ds.rows[1][1], Value::Utf8("Grace".into()));
}
