"""Date parse, dedupe, comparisons, and header/footer ingest."""

from __future__ import annotations

import datetime as dt
from pathlib import Path

import rust_data_processing as rdp


def _frame():
    schema = [
        {"name": "id", "data_type": "int64"},
        {"name": "name", "data_type": "utf8"},
        {"name": "day", "data_type": "utf8"},
    ]
    rows = [
        [1, "Ada", "2020-01-02"],
        [1, "Grace", "not-a-date"],
        [2, "Lin", None],
        [2, "Ken", " 2020-03-04 "],
    ]
    return rdp.DataFrame.from_dataset(rdp.DataSet(schema, rows))


def test_parse_date_splits_failures() -> None:
    parsed, held = rdp.parse_date(_frame(), "day", "%Y-%m-%d")
    ok = parsed.collect()
    bad = held.collect()
    assert ok.schema()[2]["data_type"] == "date"
    assert ok.to_rows()[0][2] == dt.date(2020, 1, 2)
    assert ok.to_rows()[1][2] == dt.date(2020, 3, 4)
    assert bad.to_rows()[0][2] == "not-a-date"
    assert bad.to_rows()[1][2] is None


def test_dedupe_and_transform_spec() -> None:
    frame = _frame()
    first = rdp.dedupe(frame, ["id"], "first").collect().to_rows()
    last = rdp.dedupe(frame, ["id"], "last").collect().to_rows()
    assert [row[1] for row in first] == ["Ada", "Lin"]
    assert [row[1] for row in last] == ["Grace", "Ken"]

    ds = frame.collect()
    spec = {
        "output_schema": {
            "fields": [
                {"name": "id", "data_type": "Int64"},
                {"name": "name", "data_type": "Utf8"},
                {"name": "day", "data_type": "Utf8"},
            ]
        },
        "steps": [{"Dedupe": {"columns": ["id"], "keep": "first"}}],
    }
    out = rdp.transform_apply(ds, spec)
    assert out.to_rows()[0][1] == "Ada"
    assert out.to_rows()[1][1] == "Lin"


def test_split_filter_holds_failures_aside() -> None:
    matched, held = rdp.split_filter(_frame(), "id", "gt", 1)
    assert [row[0] for row in matched.collect().to_rows()] == [2, 2]
    assert [row[0] for row in held.collect().to_rows()] == [1, 1]

    blank, present = rdp.split_filter(_frame(), "day", "is_blank")
    assert blank.collect().row_count() == 1
    assert present.collect().row_count() == 3
    assert rdp.filter_cmp(_frame(), "day", "not_blank").collect().row_count() == 3


def test_csv_header_and_footer(tmp_path: Path) -> None:
    path = tmp_path / "titled.csv"
    path.write_text("title row\nid,name\n1,Ada\n2,Grace\ntotal,ignored\n", encoding="utf-8")
    schema = [
        {"name": "id", "data_type": "int64"},
        {"name": "name", "data_type": "utf8"},
    ]
    ds = rdp.ingest_from_path(
        str(path),
        schema,
        {"header_row_index": 1, "skip_footer_rows": 1},
    )
    assert ds.to_rows() == [[1, "Ada"], [2, "Grace"]]
