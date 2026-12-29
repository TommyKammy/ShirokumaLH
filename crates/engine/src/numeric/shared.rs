//! Fuse equal fixed-decimal DISTINCT inputs inside a single aggregate node.
//! Keep the two range checks in separate projections: unused SUM may overflow
//! even though the selected AVG is representable.
use super::*;
use datafusion::arrow::array::{Array, StructArray};
use datafusion::arrow::datatypes::Field;
use datafusion::logical_expr::{Projection, create_udf};

#[derive(Clone, Copy, PartialEq)]
enum Measure {
    Sum,
    Avg,
    Count,
}

fn candidate(e: &Expr) -> Option<(&AggregateFunction, Measure)> {
    let e = match e {
        Expr::Alias(a) => a.expr.as_ref(),
        e => e,
    };
    let Expr::AggregateFunction(f) = e else {
        return None;
    };
    let kind = match f.func.name() {
        "lh_unique_sum" => Measure::Sum,
        "lh_unique_avg" => Measure::Avg,
        "count" if f.params.distinct && f.params.args.len() == 1 => Measure::Count,
        _ => return None,
    };
    // Expr::is_volatile does not descend into subquery plans.
    if e.is_volatile()
        || !f.params.order_by.is_empty()
        || e.exists(|x| {
            Ok(matches!(
                x,
                Expr::ScalarSubquery(_)
                    | Expr::Exists(_)
                    | Expr::InSubquery(_)
                    | Expr::SetComparison(_)
            ))
        })
        .unwrap_or(true)
    {
        return None;
    }
    Some((f, kind))
}

pub(super) fn combine(agg: Aggregate) -> Result<LogicalPlan> {
    let n = agg.group_expr.len();
    if agg.aggr_expr.is_empty()
        || agg
            .group_expr
            .iter()
            .any(|e| matches!(e, Expr::GroupingSet(_)))
    {
        return Ok(LogicalPlan::Aggregate(agg));
    }
    let mut fields = agg
        .schema
        .columns()
        .into_iter()
        .map(Expr::Column)
        .collect::<Vec<_>>();
    let mut changed = false;
    let mut keep = vec![];
    let mut used = vec![false; agg.aggr_expr.len()];
    for (i, e) in agg.aggr_expr.iter().enumerate() {
        if used[i] {
            continue;
        }
        let Some((f, kind)) = candidate(e) else {
            keep.push(e.clone());
            continue;
        };
        let mut params = f.params.clone();
        params.distinct = false;
        let mut matches = vec![(i, kind)];
        for (j, other) in agg.aggr_expr.iter().enumerate().skip(i + 1) {
            if used[j] {
                continue;
            }
            if let Some((g, kind)) = candidate(other) {
                let mut normalized = g.params.clone();
                normalized.distinct = false;
                if normalized == params && !matches.iter().any(|(_, k)| *k == kind) {
                    matches.push((j, kind));
                }
            }
        }
        // DataFusion has a vectorized standalone COUNT(DISTINCT).
        if matches.len() == 1 && kind == Measure::Count {
            keep.push(e.clone());
            continue;
        }
        let input = f.params.args[0].get_type(agg.input.schema())?;
        let DataType::Decimal128(_, scale @ 0..=38) = input else {
            keep.push(e.clone());
            continue;
        };
        let name = format!("__lh_distinct_pair_{i}");
        if agg.schema.has_column_with_unqualified_name(&name) {
            keep.push(e.clone());
            continue;
        }
        let expr = AggregateFunction {
            func: aggregate(input, scale),
            params,
        };
        changed = true;
        keep.push(Expr::AggregateFunction(expr).alias(&name));
        for (index, measure) in matches {
            used[index] = true;
            let (q, field) = agg.schema.qualified_field(n + index);
            let value = Expr::Column(datafusion::common::Column::new_unqualified(&name));
            let result = finish(scale, measure).call(vec![value]);
            // COUNT remains non-nullable in the projected Arrow schema.
            let result = if measure == Measure::Count {
                datafusion::functions::core::coalesce()
                    .call(vec![result, datafusion::prelude::lit(0i64)])
            } else {
                result
            };
            fields[n + index] = result.alias_qualified(q.cloned(), field.name());
        }
    }
    if !changed {
        return Ok(LogicalPlan::Aggregate(agg));
    }
    let inner = Aggregate::try_new(agg.input, agg.group_expr, keep)?;
    Ok(LogicalPlan::Projection(Projection::try_new(
        fields,
        Arc::new(LogicalPlan::Aggregate(inner)),
    )?))
}

pub(super) fn output(scale: i8) -> DataType {
    DataType::Struct(
        vec![
            Field::new("total", DataType::Decimal256(76, scale), false),
            Field::new("count", DataType::UInt64, false),
        ]
        .into(),
    )
}
pub(super) fn pair(t: &DecimalTotal) -> Result<ScalarValue> {
    let DataType::Struct(fields) = output(t.scale) else {
        unreachable!()
    };
    let sum = Decimal256Array::from(vec![t.total]).with_precision_and_scale(76, t.scale)?;
    Ok(ScalarValue::Struct(Arc::new(StructArray::try_new(
        fields,
        vec![Arc::new(sum), Arc::new(UInt64Array::from(vec![t.count]))],
        None,
    )?)))
}
fn finish(scale: i8, measure: Measure) -> ScalarUDF {
    if measure == Measure::Count {
        return create_udf(
            "lh_finish_unique_count",
            vec![output(scale)],
            DataType::Int64,
            Volatility::Immutable,
            Arc::new(|args| {
                let arrays = ColumnarValue::values_to_arrays(args)?;
                let pair = arrays[0]
                    .as_any()
                    .downcast_ref::<StructArray>()
                    .ok_or_else(|| DataFusionError::Internal("Expected decimal totals".into()))?;
                Ok(ColumnarValue::Array(
                    datafusion::arrow::compute::cast_with_options(
                        pair.column(1),
                        &DataType::Int64,
                        &datafusion::arrow::compute::CastOptions {
                            safe: false,
                            ..Default::default()
                        },
                    )?,
                ))
            }),
        );
    }
    let average = measure == Measure::Avg;
    let out_scale = if average { scale.max(6) } else { scale };
    create_udf(
        if average {
            "lh_finish_unique_avg"
        } else {
            "lh_finish_unique_sum"
        },
        vec![output(scale)],
        DataType::Decimal128(38, out_scale),
        Volatility::Immutable,
        Arc::new(move |args| {
            let arrays = ColumnarValue::values_to_arrays(args)?;
            let pair = arrays[0]
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| DataFusionError::Internal("Expected decimal totals".into()))?;
            let sums = pair
                .column(0)
                .as_any()
                .downcast_ref::<Decimal256Array>()
                .ok_or_else(|| DataFusionError::Internal("Expected decimal sum".into()))?;
            let counts = pair
                .column(1)
                .as_any()
                .downcast_ref::<UInt64Array>()
                .ok_or_else(|| DataFusionError::Internal("Expected decimal count".into()))?;
            let mut out = Vec::with_capacity(pair.len());
            for i in 0..pair.len() {
                if pair.is_null(i) {
                    out.push(None);
                    continue;
                }
                let mut t = DecimalTotal {
                    total: sums.value(i),
                    count: counts.value(i),
                    scale,
                    average,
                };
                let ScalarValue::Decimal128(value, ..) = t.evaluate()? else {
                    unreachable!()
                };
                out.push(value);
            }
            Ok(ColumnarValue::Array(Arc::new(
                Decimal128Array::from(out).with_precision_and_scale(38, out_scale)?,
            )))
        }),
    )
}

// Split each signed unscaled value into a full-width page base and an offset.
#[derive(Debug, Default)]
struct Keys {
    pages: Vec<(i128, roaring::RoaringBitmap)>,
    dispersed: bool,
    narrow: datafusion::common::HashSet<i32>,
    wide: datafusion::common::HashSet<i128>,
    scale: i8,
}

// Cap the number of bitmap containers for sparse inputs. Page ownership
// is local: a merge re-routes every key using the receiving page directory.
const PAGE_BITS: u32 = 22;
const PAGE_MASK: i128 = (1 << PAGE_BITS) - 1;

impl Keys {
    fn fallback(&mut self, x: i128) {
        if let Ok(n) = i32::try_from(x) {
            self.narrow.insert(n);
        } else {
            self.wide.insert(x);
        }
    }
    fn insert(&mut self, x: i128) {
        if let Some(page) = self.page(x & !PAGE_MASK) {
            page.insert((x & PAGE_MASK) as u32);
        } else {
            self.fallback(x);
        }
    }
    fn page(&mut self, base: i128) -> Option<&mut roaring::RoaringBitmap> {
        if self.dispersed {
            return None;
        }
        if let Some(i) = self.pages.iter().position(|(key, _)| *key == base) {
            return Some(&mut self.pages[i].1);
        }
        if self.pages.len() == 4 {
            // If the first four ranges barely filled, avoid probing all
            // four bitmaps per row. Move their keys exactly once.
            if self.pages.iter().map(|(_, p)| p.len()).sum::<u64>() < 4096 {
                self.dispersed = true;
                for (prefix, page) in std::mem::take(&mut self.pages) {
                    for v in page {
                        self.fallback(prefix | i128::from(v));
                    }
                }
            }
            return None;
        }
        self.pages.push((base, roaring::RoaringBitmap::new()));
        Some(&mut self.pages.last_mut()?.1)
    }
}

impl Accumulator for Keys {
    fn update_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let xs = v[0]
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .ok_or_else(|| DataFusionError::Internal("Expected decimal keys".into()))?;
        if self.dispersed {
            for x in xs.iter().flatten() {
                self.fallback(x);
            }
        } else {
            for x in xs.iter().flatten() {
                self.insert(x);
            }
        }
        Ok(())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        // DataFusion consumes state here. Release hash tables before the
        // next partition starts merging its partial results.
        let mut bytes = Vec::with_capacity(1 + self.narrow.len() * 4);
        bytes.push(self.pages.len() as u8);
        for (base, page) in self.pages.drain(..) {
            bytes.extend_from_slice(&base.to_le_bytes());
            page.serialize_into(&mut bytes)?;
        }
        for n in std::mem::take(&mut self.narrow) {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        let values = Decimal128Array::from_iter_values(std::mem::take(&mut self.wide))
            .with_precision_and_scale(38, self.scale)?;
        Ok(vec![
            ScalarValue::Binary(Some(bytes)),
            datafusion::common::utils::SingleRowListArrayBuilder::new(Arc::new(values))
                .build_list_scalar(),
        ])
    }

    fn merge_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        use datafusion::arrow::array::{BinaryArray, ListArray};
        let sets = v[0]
            .as_any()
            .downcast_ref::<BinaryArray>()
            .ok_or_else(|| DataFusionError::Internal("Expected compact keys".into()))?;
        let lists = v[1]
            .as_any()
            .downcast_ref::<ListArray>()
            .ok_or_else(|| DataFusionError::Internal("Expected wide keys".into()))?;
        for bytes in sets.iter().flatten() {
            use std::io::Read;
            let mut input = bytes;
            let mut count = [0];
            input.read_exact(&mut count)?;
            for _ in 0..count[0] {
                let mut prefix = [0; 16];
                input.read_exact(&mut prefix)?;
                let base = i128::from_le_bytes(prefix);
                let values = roaring::RoaringBitmap::deserialize_from(&mut input)?;
                if let Some(page) = self.page(base) {
                    *page |= values;
                } else {
                    for v in values.iter() {
                        self.fallback(base | i128::from(v));
                    }
                }
            }
            while !input.is_empty() {
                let mut n = [0; 4];
                input.read_exact(&mut n)?;
                self.insert(i32::from_le_bytes(n).into());
            }
        }
        for list in lists.iter().flatten() {
            self.update_batch(&[list])?;
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let mut total = DecimalTotal {
            total: i256::from_i128(0),
            count: 0,
            scale: self.scale,
            average: false,
        };
        for (base, page) in &self.pages {
            // At most 2^22 offsets below 2^22. Multiply the signed base
            // in 256 bits before cancellation across positive/negative pages.
            let offsets = page.iter().map(i128::from).sum::<i128>();
            let sum = i256::from_i128(*base) * i256::from_i128(page.len().into())
                + i256::from_i128(offsets);
            total.add(sum, page.len())?;
        }
        let small = self.narrow.iter().copied().map(i64::from).sum::<i64>();
        total.add(i256::from_i128(small.into()), self.narrow.len() as u64)?;
        for &x in &self.wide {
            total.add(i256::from_i128(x), 1)?;
        }
        pair(&total)
    }

    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.narrow.capacity() * 5
            + self.wide.capacity() * 17
            + self.pages.capacity() * std::mem::size_of::<(i128, roaring::RoaringBitmap)>()
            + self
                .pages
                .iter()
                .map(|(_, p)| {
                    let stats = p.statistics();
                    stats.n_containers as usize * 32
            // roaring 0.11.5 reports bitset capacity in bits. Each dense
            // container covers 2^16 bits, regardless of the number of keys.
            + stats.n_bitset_containers as usize * (65536 / 8)
            + (stats.n_bytes_array_containers + stats.n_bytes_run_containers) as usize
                })
                .sum::<usize>()
    }
}

fn aggregate(input: DataType, scale: i8) -> Arc<AggregateUDF> {
    Arc::new(create_udaf(
        "lh_unique_pair",
        vec![input],
        Arc::new(output(scale)),
        Volatility::Immutable,
        Arc::new(move |_| {
            Ok(Box::new(Keys {
                scale,
                ..Default::default()
            }))
        }),
        Arc::new(vec![
            DataType::Binary,
            DataType::new_list(DataType::Decimal128(38, scale), true),
        ]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_page_and_hash_states_deduplicate_in_both_orders() {
        let large = 10i128.pow(37);
        let mut values = (0..5000).map(i128::from).collect::<Vec<_>>();
        values.extend([large, -large, 1 << 25, 1 << 28, 1 << 32]);
        let expected = pair(&DecimalTotal {
            total: i256::from_i128(values.iter().sum()),
            count: values.len() as u64,
            scale: 0,
            average: false,
        })
        .unwrap();
        for reverse in [false, true] {
            let mut merged = Keys::default();
            for sparse_first in [reverse, !reverse] {
                let mut v = values.clone();
                if sparse_first {
                    v.reverse();
                }
                let mut source = Keys::default();
                source
                    .update_batch(&[Arc::new(Decimal128Array::from(v))])
                    .unwrap();
                assert_eq!(source.dispersed, sparse_first);
                let arrays = source
                    .state()
                    .unwrap()
                    .iter()
                    .map(|x| x.to_array().unwrap())
                    .collect::<Vec<_>>();
                merged.merge_batch(&arrays).unwrap();
            }
            assert_eq!(merged.evaluate().unwrap(), expected);
        }
    }

    #[test]
    fn dispersed_memory_is_lower_than_retractable_state() {
        for multiplier in [19997i128, 10i128.pow(32) + 177] {
            let xs: ArrayRef = Arc::new(Decimal128Array::from_iter_values(
                (0..100000).map(|i| i128::from(i) * multiplier),
            ));
            let mut prior = UniqueTotal {
                inner: DecimalTotal {
                    total: i256::ZERO,
                    count: 0,
                    scale: 0,
                    average: false,
                },
                keys: Default::default(),
            };
            let mut keys = Keys::default();
            prior.update_batch(std::slice::from_ref(&xs)).unwrap();
            keys.update_batch(&[xs]).unwrap();
            assert_eq!(keys.evaluate().unwrap(), pair(&prior.inner).unwrap());
            eprintln!(
                "100k keys stride={multiplier} old_bytes={} new_bytes={}",
                prior.size(),
                keys.size()
            );
            assert!(keys.size() < prior.size());
        }
    }

    #[test]
    fn merge_routes_partial_pages_by_value_not_slot() {
        let large = 10i128.pow(37);
        let values = [
            large,
            -large,
            1,
            1 << 25,
            1 << 28,
            1 << 32,
            -1,
            0,
            -large + 1,
        ];
        let mut merged = Keys::default();
        for reverse in [false, true] {
            let mut part = values;
            if reverse {
                part.reverse();
            }
            let mut local = Keys::default();
            local
                .update_batch(&[Arc::new(Decimal128Array::from(part.to_vec()))])
                .unwrap();
            assert!(local.dispersed);
            let arrays = local
                .state()
                .unwrap()
                .iter()
                .map(|v| v.to_array().unwrap())
                .collect::<Vec<_>>();
            merged.merge_batch(&arrays).unwrap();
        }
        assert_eq!(
            merged.evaluate().unwrap(),
            pair(&DecimalTotal {
                total: i256::from_i128(values.iter().sum()),
                count: 9,
                scale: 0,
                average: false
            })
            .unwrap()
        );
    }
}
