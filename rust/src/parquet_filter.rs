//! Conservative page pruning followed by exact filtering before output decoding.
use arrow::datatypes::Schema;
use arrow::error::ArrowError;
use parquet::arrow::arrow_reader::{
    ArrowPredicateFn, ArrowReaderOptions, RowFilter, RowSelection, RowSelector,
};
use parquet::arrow::ProjectionMask;
use parquet::file::metadata::{PageIndexPolicy, ParquetMetaData};
use parquet::file::page_index::column_index::ColumnIndexMetaData;
use parquet::file::statistics::Statistics;
use parquet::schema::types::SchemaDescriptor;

use crate::filter::PreparedFilter;
use crate::{CancellationToken, FilterExpr, InterchangeError, Result};

pub(crate) fn reader_options(filter: Option<&FilterExpr>) -> ArrowReaderOptions {
    ArrowReaderOptions::new().with_page_index_policy(if filter.is_some() {
        PageIndexPolicy::Optional
    } else {
        PageIndexPolicy::Skip
    })
}

pub(crate) fn row_filter(
    filter: &FilterExpr,
    schema: &Schema,
    parquet_schema: &SchemaDescriptor,
    cancellation: CancellationToken,
) -> Result<RowFilter> {
    let mut columns = Vec::new();
    filter.columns(&mut columns);
    // Parquet returns projected fields in schema order, regardless of predicate order.
    let indices = schema
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, field)| columns.contains(field.name()))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let prepared = filter.prepare(&schema.project(&indices)?)?;
    let predicate = ArrowPredicateFn::new(
        ProjectionMask::roots(parquet_schema, indices),
        move |batch| {
            if cancellation.is_cancelled() {
                return Err(ArrowError::ExternalError(Box::new(
                    InterchangeError::StreamCancelled,
                )));
            }
            prepared
                .evaluate(&batch)
                .map_err(|error| ArrowError::ExternalError(Box::new(error)))
        },
    );
    Ok(RowFilter::new(vec![Box::new(predicate)]))
}

pub(crate) fn select_pages(
    filter: &PreparedFilter,
    metadata: &ParquetMetaData,
    group_index: usize,
) -> RowSelection {
    let group = metadata.row_group(group_index);
    let rows = group.num_rows() as usize;
    let all = || RowSelection::from(vec![RowSelector::select(rows)]);
    let column = match filter {
        PreparedFilter::Junction { and, filters } => {
            let initial = if *and {
                all()
            } else {
                RowSelection::from(vec![RowSelector::skip(rows)])
            };
            return filters.iter().fold(initial, |selection, filter| {
                let next = select_pages(filter, metadata, group_index);
                if *and {
                    selection.intersection(&next)
                } else {
                    selection.union(&next)
                }
            });
        }
        PreparedFilter::Compare { column, .. }
        | PreparedFilter::In { column, .. }
        | PreparedFilter::Null { column, .. } => column,
    };
    let Some(index) = group.columns().iter().position(|c| {
        c.column_descr().path().parts() == [column.as_str()]
            && c.column_descr().max_rep_level() == 0
    }) else {
        return all();
    };
    let indexes = metadata.page_index_for_row_group(group_index);
    let (Some(stats), Some(offsets)) = (indexes.column_index(index), indexes.offset_index(index))
    else {
        return all();
    };
    let pages = offsets.page_locations();
    // Only trust row-aligned, complete page ranges. Missing statistics never remove rows.
    if pages.is_empty()
        || pages.len() as u64 != stats.num_pages()
        || pages[0].first_row_index != 0
        || pages
            .windows(2)
            .any(|p| p[0].first_row_index >= p[1].first_row_index)
        || pages.last().unwrap().first_row_index >= group.num_rows()
    {
        return all();
    }
    pages
        .iter()
        .enumerate()
        .map(|(page, location)| {
            let end = pages
                .get(page + 1)
                .map_or(group.num_rows(), |p| p.first_row_index);
            let count = (end - location.first_row_index) as usize;
            let statistics = page_statistics(stats, page, count as u64);
            if filter.may_match_statistics(count as u64, &|_| {
                Some((&statistics, group.column(index).column_descr()))
            }) {
                RowSelector::select(count)
            } else {
                RowSelector::skip(count)
            }
        })
        .collect()
}

fn page_statistics(index: &ColumnIndexMetaData, page: usize, rows: u64) -> Statistics {
    let nulls = if index.is_null_page(page) {
        Some(rows)
    } else {
        index
            .null_count(page)
            .and_then(|n| u64::try_from(n).ok())
            .filter(|&n| n <= rows)
    };
    match index {
        ColumnIndexMetaData::BOOLEAN(s) => Statistics::boolean(
            s.min_value(page).copied(),
            s.max_value(page).copied(),
            None,
            nulls,
            false,
        ),
        ColumnIndexMetaData::INT32(s) => Statistics::int32(
            s.min_value(page).copied(),
            s.max_value(page).copied(),
            None,
            nulls,
            false,
        ),
        ColumnIndexMetaData::INT64(s) => Statistics::int64(
            s.min_value(page).copied(),
            s.max_value(page).copied(),
            None,
            nulls,
            false,
        ),
        ColumnIndexMetaData::FIXED_LEN_BYTE_ARRAY(s) => Statistics::fixed_len_byte_array(
            s.min_value(page).map(|bytes| bytes.to_vec().into()),
            s.max_value(page).map(|bytes| bytes.to_vec().into()),
            None,
            nulls,
            false,
        ),
        // String page bounds may be truncated. Float bounds exclude NaNs. Keep their rows
        // unless null counts prove absence; the predicate still evaluates their values.
        _ => Statistics::boolean(None, None, None, nulls, false),
    }
}
