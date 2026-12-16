



Add these four, on the Python API, so a recipe can name them.

1. **Date parse.** A column can be cast to a date with one format string, for example `%Y-%m-%d`. A value that does not match is held aside with the row, not dropped quietly and not turned into null. The success type is a date, not `Utf8`.
2. **Dedupe that drops rows.** Given one or more key columns and `keep` of `first` or `last`, the result has one row per key. This is a transform, not a validation report.
3. **Comparisons.** A filter can be `eq`, `neq`, `gt`, `gte`, `lt`, `lte`, `is_blank`, or `not_blank`. `eq` takes a value. `not_blank` is the current not-null filter. `is_blank` is the other way. A failed comparison is the row the caller holds aside. `on_false` stays the caller’s choice. The engine does the comparison.
4. **Header row and footer skip.** Ingest can take `header_row_index` (0 is the first row) and `skip_footer_rows`. The named sheet option stays. A file whose header is not row 0 can still be read.





cargo test --locked --manifest-path bindings/jvm-sys/Cargo.toml --features link-main recipe_ops
pytest python-wrapper/tests/test_recipe_surface.py



sudo apt install rustup
rustup default stable


cd python-wrapper
uv run maturin develop --release
uv run pytest tests/test_recipe_surface.py

cargo test --locked --manifest-path bindings/jvm-sys/Cargo.toml --features link-main recipe_ops
