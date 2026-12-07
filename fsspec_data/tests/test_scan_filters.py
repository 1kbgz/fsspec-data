import math

import fsspec
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import pytest

from fsspec_data import DataSource, FileDataSource, ScanRequest, SinkDataSource


def comparison(column, operation, value):
    return {"op": "compare", "column": column, "comparison": operation, "value": value}


class TableSource(DataSource):
    def __init__(self, table):
        self.table = table
        self.reads = []

    def schema(self, path):
        return self.table.schema

    def scan(self, path, *, batch_size=1024, row_limit=None, byte_limit=None):  # ty: ignore[incompatible-method-override]  # legacy provider
        self.reads.append((row_limit, byte_limit))
        assert row_limit is None and byte_limit is None
        return iter(self.table.to_batches(max_chunksize=batch_size))


def collect(source, request, **options):
    stream = source.scan("rows", request=request, **options)
    return pa.Table.from_batches(list(stream), schema=stream.schema)


@pytest.fixture
def table():
    return pa.table({"n": [0, 1, None, 10, 11, None, 20, 21, 22], "label": list("abcdefghi")})


@pytest.mark.parametrize("operation", ["eq", "ne", "lt", "le", "gt", "ge"])
@pytest.mark.parametrize("statistics", [True, False])
def test_parquet_matches_arrow_filtering(tmp_path, table, operation, statistics):
    path = tmp_path / "rows.parquet"
    pq.write_table(table, path, row_group_size=3, write_statistics=statistics)
    source = FileDataSource(fsspec.filesystem("file"))
    kernels = {"eq": "equal", "ne": "not_equal", "lt": "less", "le": "less_equal", "gt": "greater", "ge": "greater_equal"}
    for value in [-1, 0, 1, 9, 10, 11, 12, 20, 21, 22, 23]:
        request = ScanRequest(columns=["label", "label"], row_offset=1, filter=comparison("n", operation, value))
        stream = source.scan(str(path), request=request, batch_size=1, row_limit=2)
        actual = pa.Table.from_batches(list(stream), schema=stream.schema)
        expected = table.filter(pc.call_function(kernels[operation], [table["n"], pa.scalar(value)])).slice(1, 2).select(["label", "label"])
        assert actual.equals(expected)


@pytest.mark.parametrize("source_kind", ["generic", "parquet", "csv"])
def test_nested_boolean_filters_and_nulls(tmp_path, table, source_kind):
    source = TableSource(table)
    path = "rows"
    if source_kind != "generic":
        path = str(tmp_path / f"rows.{source_kind}")
        if source_kind == "parquet":
            pq.write_table(table, path, row_group_size=3)
        else:
            import pyarrow.csv

            pyarrow.csv.write_csv(table, path)
        source = FileDataSource(fsspec.filesystem("file"))
    expression = {
        "op": "or",
        "filters": [
            {"op": "and", "filters": [comparison("n", "ge", 10), comparison("n", "lt", 20)]},
            {"op": "is_null", "column": "n"},
            {"op": "in", "column": "n", "values": [22]},
        ],
    }
    stream = source.scan_request(path, ScanRequest(filter=expression, columns=["label"]), batch_size=2)
    assert pa.Table.from_batches(list(stream), schema=stream.schema).to_pydict() == {"label": ["c", "d", "e", "f", "i"]}


@pytest.mark.parametrize(
    "expression,expected",
    [
        ({"op": "and", "filters": []}, 9),
        ({"op": "or", "filters": []}, 0),
        ({"op": "in", "column": "n", "values": []}, 0),
        ({"op": "is_not_null", "column": "n"}, 7),
    ],
)
def test_empty_conditions_and_null_tests(table, expression, expected):
    assert collect(TableSource(table), ScanRequest(filter=expression)).num_rows == expected


def test_projection_can_be_empty_and_retains_row_counts(table):
    result = collect(TableSource(table), ScanRequest(columns=[], filter=comparison("n", "ge", 10)), batch_size=2, row_limit=4)
    assert result.num_columns == 0
    assert result.num_rows == 4


@pytest.mark.parametrize(
    "dtype,values,literal",
    [
        (pa.int8(), [-128, None, 127], 127),
        (pa.uint8(), [0, None, 255], 255),
        (pa.int16(), [-32768, None, 32767], 32767),
        (pa.uint16(), [0, None, 65535], 65535),
        (pa.int32(), [-(2**31), None, 2**31 - 1], 2**31 - 1),
        (pa.uint32(), [0, None, 2**32 - 1], 2**32 - 1),
        (pa.int64(), [-(2**63), None, 2**63 - 1], 2**63 - 1),
        (pa.uint64(), [0, None, 2**64 - 1], 2**64 - 1),
        (pa.bool_(), [False, None, True], True),
        (pa.string(), ["a", None, "é"], "é"),
        (pa.large_string(), ["a", None, "z"], "z"),
        (pa.string_view(), ["a", None, "z"], "z"),
    ],
)
def test_scalar_types_match_without_coercion(dtype, values, literal):
    source = TableSource(pa.table({"value": pa.array(values, type=dtype)}))
    assert collect(source, ScanRequest(filter=comparison("value", "eq", literal))).column(0).to_pylist() == [literal]


@pytest.mark.parametrize("operation", ["eq", "ne", "lt", "le", "gt", "ge"])
def test_float_comparisons_match_ieee_semantics(operation):
    values = pa.array([None, -math.inf, -1.0, -0.0, 0.0, 1.0, math.inf, math.nan])
    source = TableSource(pa.table({"f": values, "index": range(len(values))}))
    kernel = {"eq": "equal", "ne": "not_equal", "lt": "less", "le": "less_equal", "gt": "greater", "ge": "greater_equal"}[operation]
    expected = source.table.filter(pc.call_function(kernel, [values, pa.scalar(0.0)])).select(["index"])
    assert collect(source, ScanRequest(columns=["index"], filter=comparison("f", operation, 0.0))).equals(expected)


@pytest.mark.parametrize(
    "dtype,value",
    [
        (pa.int8(), 128),
        (pa.uint8(), -1),
        (pa.uint8(), 256),
        (pa.int64(), 1.2),
        (pa.int64(), True),
        (pa.int64(), "2"),
        (pa.string(), 2),
        (pa.bool_(), 1),
        (pa.float64(), 2**53 + 1),
        (pa.float32(), 1.0),
        (pa.timestamp("us"), 1),
        (pa.int64(), None),
    ],
)
def test_invalid_literals_fail_before_iteration_even_with_zero_limit(dtype, value):
    source = TableSource(pa.table({"value": pa.array([], type=dtype)}))
    with pytest.raises(ValueError):
        source.scan_request("rows", ScanRequest(filter=comparison("value", "eq", value)), row_limit=0)


def test_unknown_and_ambiguous_fields_are_errors(table):
    with pytest.raises(ValueError, match="missing"):
        TableSource(table).scan_request("rows", ScanRequest(filter={"op": "is_null", "column": "missing"}))
    duplicate = pa.Table.from_arrays([pa.array([1]), pa.array([2])], names=["n", "n"])
    with pytest.raises(ValueError, match="ambiguous"):
        TableSource(duplicate).scan_request("rows", ScanRequest(filter=comparison("n", "eq", 1)))


def test_requests_copy_inputs_and_validate_expression_shape():
    expression = {"op": "in", "column": "n", "values": [1, 2]}
    columns = ["n"]
    request = ScanRequest(columns=columns, filter=expression)
    expression["values"].clear()
    columns.clear()
    copied = request.filter
    assert copied is not None
    copied["values"].clear()
    assert request.columns == ("n",)
    assert request.filter == {"op": "in", "column": "n", "values": [1, 2]}
    for bad in ({"op": "sql", "query": "n > 1"}, {"op": "is_null", "column": "n", "extra": True}):
        with pytest.raises(ValueError):
            ScanRequest(filter=bad)
    for offset in (-1, True, 1.5):
        with pytest.raises(ValueError):
            ScanRequest(row_offset=offset)  # ty: ignore[invalid-argument-type]
    with pytest.raises(TypeError):
        ScanRequest(columns="name")
    with pytest.raises(ValueError):
        ScanRequest(filter=comparison("n", "eq", math.nan))


def test_limits_and_cancellation(table):
    source = TableSource(table)
    request = ScanRequest(filter=comparison("n", "ge", 20))
    assert collect(source, request, row_limit=1).column(0).to_pylist() == [20]
    stream = source.scan_request("rows", request)
    stream.cancel()
    with pytest.raises(RuntimeError, match="cancel"):
        next(stream)
    with pytest.raises(ValueError, match="byte limit"):
        collect(source, request, byte_limit=1)


def test_source_errors_are_not_hidden(table):
    class Failing(TableSource):
        def scan(self, *args, **kwargs):
            yield table.to_batches()[0]
            raise OSError("read failed")

    with pytest.raises(OSError, match="read failed"):
        collect(Failing(table), ScanRequest(filter=comparison("n", "gt", 100)))


def test_legacy_provider_can_name_its_request_argument(table):
    class Provider(TableSource):
        def scan_request(self, path, selection, **options):  # ty: ignore[lost-keyword-for-regular-parameter]  # legacy hook
            return super().scan_request(path, selection, **options)

    assert collect(Provider(table), ScanRequest(columns=["label"], row_offset=2), row_limit=1).to_pydict() == {"label": ["c"]}


def test_sink_wrapper_preserves_request_dispatch(table):
    class Recording(TableSource):
        def scan_request(self, path, request, **options):
            assert request.filter == comparison("n", "eq", 10)
            return super().scan_request(path, request, **options)

    assert collect(SinkDataSource(Recording(table), {}), ScanRequest(filter=comparison("n", "eq", 10))).num_rows == 1


def test_parquet_prunes_reads_without_projecting_filter_columns(tmp_path, monkeypatch):
    table = pa.table({"n": range(30), "label": [str(n) for n in range(30)], "unused": ["unused" * 100] * 30})
    path = tmp_path / "rows.parquet"
    pq.write_table(table, path, row_group_size=10)
    metadata = pq.read_metadata(path)
    filesystem = fsspec.filesystem("file")
    reads = []

    cat_ranges = filesystem.cat_ranges

    def recording(paths, starts, ends, **options):
        reads.extend(zip(starts, ends))
        return cat_ranges(paths, starts, ends, **options)

    monkeypatch.setattr(filesystem, "cat_ranges", recording)
    source = FileDataSource(filesystem)
    stream = source.scan_request(str(path), ScanRequest(columns=["label"], filter=comparison("n", "ge", 20)), row_limit=2)
    assert pa.Table.from_batches(list(stream), schema=stream.schema).to_pydict() == {"label": ["20", "21"]}
    normalized = [(start if start >= 0 else path.stat().st_size + start, end or path.stat().st_size) for start, end in reads]
    for row_group, column in [(g, c) for g in range(2) for c in range(3)] + [(2, 2)]:
        chunk = metadata.row_group(row_group).column(column)
        start = chunk.dictionary_page_offset or chunk.data_page_offset
        end = start + chunk.total_compressed_size
        assert not any(a < end and b > start for a, b in normalized), (row_group, column, normalized)


@pytest.mark.parametrize(
    "values,dtype,expression",
    [
        ([None, None, 1, 2, 3, 4], pa.int32(), {"op": "is_not_null", "column": "n"}),
        ([None, None, 1, 2, 3, 4], pa.int32(), {"op": "is_null", "column": "n"}),
        ([0, 1, 2**32 - 2, 2**32 - 1], pa.uint32(), comparison("n", "ge", 2**32 - 2)),
        ([0, 1, 2**64 - 2, 2**64 - 1], pa.uint64(), comparison("n", "ge", 2**64 - 2)),
        (["a", "b", "é", "ž"], pa.string(), comparison("n", "ge", "é")),
        ([-0.0, 0.0, math.nan, 1.0], pa.float64(), comparison("n", "eq", 0.0)),
        ([-0.0, 0.0, math.nan, 1.0], pa.float64(), comparison("n", "gt", 0.0)),
    ],
)
def test_parquet_pruning_preserves_scalar_semantics(tmp_path, values, dtype, expression):
    table = pa.table({"n": pa.array(values, type=dtype), "row": range(len(values))})
    expected = collect(TableSource(table), ScanRequest(columns=["row"], filter=expression))
    path = tmp_path / "typed.parquet"
    pq.write_table(table, path, row_group_size=2)
    stream = FileDataSource(fsspec.filesystem("file")).scan_request(str(path), ScanRequest(columns=["row"], filter=expression))
    assert pa.Table.from_batches(list(stream), schema=stream.schema).equals(expected)


def test_ambiguous_filter_field_cannot_be_hidden_by_projection():
    table = pa.Table.from_arrays([pa.array([1]), pa.array([2]), pa.array(["x"])], names=["n", "n", "label"])
    with pytest.raises(ValueError, match="ambiguous"):
        TableSource(table).scan_request("rows", ScanRequest(columns=["label"], filter=comparison("n", "eq", 1)))


def test_batch_schema_changes_fail_instead_of_misreading_columns(table):
    class Changing(TableSource):
        def scan(self, path, **options):
            yield pa.record_batch({"n": ["wrong type"], "label": ["a"]})

    with pytest.raises(ValueError, match="schema changed"):
        collect(Changing(table), ScanRequest(filter=comparison("n", "eq", 1)))


@pytest.mark.parametrize("page_index", [False, True])
@pytest.mark.parametrize("operation", ["eq", "ne", "lt", "le", "gt", "ge"])
@pytest.mark.parametrize(
    "dtype,values,literal",
    [
        (pa.int8(), [-128, None, 127], 127),
        (pa.int16(), [-32768, None, 32767], 32767),
        (pa.int32(), [-(2**31), None, 2**31 - 1], 2**31 - 1),
        (pa.uint32(), [0, None, 2**32 - 1], 2**32 - 1),
        (pa.uint64(), [0, None, 2**64 - 1], 2**64 - 1),
        (pa.float64(), [math.nan, -0.0, 0.0, None, -math.inf, math.inf], 0.0),
        (pa.string(), ["a" * 100, None, "é" * 100], "é" * 100),
    ],
)
def test_indexed_scalar_filters_match_arrow(tmp_path, page_index, operation, dtype, values, literal):
    values = [value for value in values for _ in range(30)]
    table = pa.table({"value": pa.array(values, type=dtype), "row": range(len(values))})
    path = tmp_path / "indexed.parquet"
    pq.write_table(table, path, write_page_index=page_index, write_batch_size=10, data_page_size=32, use_dictionary=False)
    source = FileDataSource(fsspec.filesystem("file"))
    request = ScanRequest(filter=comparison("value", operation, literal), columns=["row", "row"], row_offset=1)
    stream = source.scan_request(str(path), request, batch_size=7, row_limit=43)
    actual = pa.Table.from_batches(list(stream), schema=stream.schema)
    kernel = {"eq": "equal", "ne": "not_equal", "lt": "less", "le": "less_equal", "gt": "greater", "ge": "greater_equal"}[operation]
    expected = table.filter(pc.call_function(kernel, [table["value"], pa.scalar(literal, type=dtype)])).slice(1, 43).select(["row", "row"])
    assert actual.equals(expected)


def typed_cases():
    from datetime import date
    from decimal import Decimal

    cases: list[tuple[pa.DataType, list[object], dict[str, object], object]] = [
        (dtype, [date(1969, 12, 31), None, date(1970, 1, 1), date(1970, 1, 2)], {"type": "date", "value": "1970-01-01"}, date(1970, 1, 1))
        for dtype in (pa.date32(), pa.date64())
    ]
    for unit in ["s", "ms", "us", "ns"]:
        for tz in [None, "UTC", "America/New_York"]:
            cases.append((pa.timestamp(unit, tz=tz), [-1, None, 0, 1], {"type": "timestamp", "value": 0, "unit": unit, "timezone": tz}, 0))
    for dtype in [pa.decimal32(7, 2), pa.decimal64(16, 4), pa.decimal128(38, 10), pa.decimal256(60, 20)]:
        cases.append((dtype, [Decimal("-1.2"), None, Decimal(0), Decimal("1.2")], {"type": "decimal", "value": "0.000"}, Decimal(0)))
    return cases


@pytest.mark.parametrize("dtype,values,literal,scalar", typed_cases())
@pytest.mark.parametrize("source_kind", ["generic", "parquet"])
def test_typed_filters_match_arrow(tmp_path, dtype, values, literal, scalar, source_kind):
    table = pa.table({"value": pa.array(values * 3, type=dtype), "row": range(12)})
    source = TableSource(table)
    path = "rows"
    if source_kind == "parquet":
        path = str(tmp_path / "typed.parquet")
        pq.write_table(table, path, row_group_size=4, write_page_index=True, write_batch_size=1, data_page_size=16)
        source = FileDataSource(fsspec.filesystem("file"))
        if pa.types.is_timestamp(dtype):
            # Parquet normalizes second timestamps; bind literals to the decoded schema.
            literal = {**literal, "timezone": source.schema(path).field("value").type.tz}
    for operation, kernel in {"eq": "equal", "ne": "not_equal", "lt": "less", "le": "less_equal", "gt": "greater", "ge": "greater_equal"}.items():
        expression = comparison("value", operation, literal)
        request = ScanRequest(filter=expression, columns=["row", "row"], row_offset=1)
        stream = source.scan_request(path, request, batch_size=2, row_limit=3)
        actual = pa.Table.from_batches(list(stream), schema=stream.schema)
        expected = table.filter(pc.call_function(kernel, [table["value"], pa.scalar(scalar, type=dtype)])).slice(1, 3).select(["row", "row"])
        assert actual.equals(expected)
    expression = {"op": "or", "filters": [{"op": "in", "column": "value", "values": [literal]}, {"op": "is_null", "column": "value"}]}
    stream = source.scan_request(path, ScanRequest(filter=expression, columns=["row"]))
    assert pa.Table.from_batches(list(stream), schema=stream.schema).to_pydict() == {"row": [1, 2, 5, 6, 9, 10]}


@pytest.mark.parametrize(
    "dtype,literal",
    [
        (pa.date32(), {"type": "date", "value": "2026-02-30"}),
        (pa.timestamp("us"), {"type": "timestamp", "value": 1, "unit": "ns"}),
        (pa.timestamp("ns"), {"type": "timestamp", "value": 2**63 - 1, "unit": "s"}),
        (pa.timestamp("us", tz="UTC"), {"type": "timestamp", "value": 0, "unit": "us"}),
        (pa.timestamp("us"), {"type": "timestamp", "value": 0, "unit": "us", "timezone": "UTC"}),
        (pa.timestamp("us", tz="UTC"), {"type": "timestamp", "value": 0, "unit": "us", "timezone": "Etc/UTC"}),
        (pa.decimal128(4, 2), {"type": "decimal", "value": "100.00"}),
        (pa.decimal128(4, 2), {"type": "decimal", "value": "1.001"}),
        (pa.decimal128(4, 2), {"type": "decimal", "value": "1e-2"}),
        (pa.decimal128(4, 2), {"type": "decimal", "value": 1.2}),
        (pa.string(), {"type": "decimal", "value": "1.2"}),
    ],
)
def test_typed_literals_reject_loss_and_type_mismatches(dtype, literal):
    source = TableSource(pa.table({"value": pa.array([], type=dtype)}))
    with pytest.raises(ValueError):
        source.scan_request("rows", ScanRequest(filter=comparison("value", "eq", literal)), row_limit=0)


def test_typed_decimal_negative_scale_and_timestamp_exact_rescaling():
    from decimal import Decimal

    table = pa.table({"value": pa.array([Decimal(1200), Decimal(1300)], type=pa.decimal128(2, -2))})
    result = collect(TableSource(table), ScanRequest(filter=comparison("value", "eq", {"type": "decimal", "value": "1200.00"})))
    assert result.column(0).to_pylist() == [Decimal(1200)]
    table = pa.table({"value": pa.array([-1, 0, 1], type=pa.timestamp("ms"))})
    result = collect(TableSource(table), ScanRequest(filter=comparison("value", "eq", {"type": "timestamp", "value": -1000, "unit": "us"})))
    assert result.column(0).cast(pa.int64()).to_pylist() == [-1]
    assert ScanRequest.literal_types == {"date", "timestamp", "decimal"}
