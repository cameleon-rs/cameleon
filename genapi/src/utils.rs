/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::{borrow::Cow, collections::HashMap, convert::TryInto};

use super::{
    elem_type::{Endianness, NamedValue, Sign, Slope},
    formula::{BinOpKind, EvaluationResult, Expr, Formula, UnOpKind},
    interface::{IBoolean, IEnumeration, IFloat, IInteger, IncrementMode},
    store::{CacheStore, NodeId, NodeStore, ValueStore},
    Device, GenApiError, GenApiResult, ValueCtxt,
};

pub(super) fn bool_from_id<T: ValueStore, U: CacheStore>(
    node_id: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<bool> {
    if let Some(node) = node_id.as_iboolean_kind(store) {
        node.value(device, store, cx)
    } else if let Some(node) = node_id.as_iinteger_kind(store) {
        Ok(node.value(device, store, cx)? == 1)
    } else {
        Err(GenApiError::invalid_node(
            "the node doesn't implement `IInteger` nor `IBoolean".into(),
        ))
    }
}

pub(super) fn int_from_slice(
    slice: &[u8],
    endianness: Endianness,
    sign: Sign,
) -> GenApiResult<i64> {
    macro_rules! convert_from_slice {
        ($(($len:literal, $signed_ty:ty, $unsigned_ty:ty)),*) => {
            match (slice.len(), endianness, sign) {
                $(
                    ($len, Endianness::LE, Sign::Signed) => Ok(i64::from(<$signed_ty>::from_le_bytes(slice.try_into().unwrap()))),
                    ($len, Endianness::LE, Sign::Unsigned) => Ok(<$unsigned_ty>::from_le_bytes(slice.try_into().unwrap()) as i64),
                    ($len, Endianness::BE, Sign::Signed) => Ok(i64::from(<$signed_ty>::from_be_bytes(slice.try_into().unwrap()))),
                    ($len, Endianness::BE, Sign::Unsigned) => Ok(<$unsigned_ty>::from_be_bytes(slice.try_into().unwrap()) as i64),
                )*
                _ => Err(GenApiError::invalid_buffer("buffer length must be either 1/2/4/8 to convert to i64".into()))
            }
        }
    }

    convert_from_slice!((8, i64, u64), (4, i32, u32), (2, i16, u16), (1, i8, u8))
}

pub(super) fn bytes_from_int(
    value: i64,
    buf: &mut [u8],
    endianness: Endianness,
    sign: Sign,
) -> GenApiResult<()> {
    macro_rules! convert_to_slice {
        ($(($len:literal, $signed_ty:ty, $unsigned_ty:ty)),*) => {
            match (buf.len(), endianness, sign) {
                $(
                    ($len, Endianness::LE, Sign::Signed) => Ok(buf.copy_from_slice(&(value as $signed_ty).to_le_bytes())),
                    ($len, Endianness::LE, Sign::Unsigned) => Ok(buf.copy_from_slice(&(value as $unsigned_ty).to_le_bytes())),
                    ($len, Endianness::BE, Sign::Signed) => Ok(buf.copy_from_slice(&(value as $signed_ty).to_be_bytes())),
                    ($len, Endianness::BE, Sign::Unsigned) => Ok(buf.copy_from_slice(&(value as $unsigned_ty).to_be_bytes())),
                )*
                _ => Err(GenApiError::invalid_buffer("buffer length must be either 1/2/4/8 to convert to i64".into()))
            }
        }
    }

    convert_to_slice!((8, i64, u64), (4, i32, u32), (2, i16, u16), (1, i8, u8))
}

pub(super) fn float_from_slice(slice: &[u8], endianness: Endianness) -> GenApiResult<f64> {
    match (slice.len(), endianness) {
        (8, Endianness::LE) => Ok(f64::from_le_bytes(slice.try_into().unwrap())),
        (8, Endianness::BE) => Ok(f64::from_be_bytes(slice.try_into().unwrap())),
        (4, Endianness::LE) => Ok(f64::from(f32::from_le_bytes(slice.try_into().unwrap()))),
        (4, Endianness::BE) => Ok(f64::from(f32::from_be_bytes(slice.try_into().unwrap()))),
        _ => Err(GenApiError::invalid_buffer(
            "buffer length must be either 4/8 to convert to f64".into(),
        )),
    }
}

pub(super) fn bytes_from_float(
    value: f64,
    buf: &mut [u8],
    endianness: Endianness,
) -> GenApiResult<()> {
    match (buf.len(), endianness) {
        (8, Endianness::LE) => {
            buf.copy_from_slice(&value.to_le_bytes());
            Ok(())
        }
        (4, Endianness::LE) => {
            buf.copy_from_slice(&(value as f32).to_le_bytes());
            Ok(())
        }
        (8, Endianness::BE) => {
            buf.copy_from_slice(&value.to_be_bytes());
            Ok(())
        }
        (4, Endianness::BE) => {
            buf.copy_from_slice(&(value as f32).to_be_bytes());
            Ok(())
        }
        _ => Err(GenApiError::invalid_buffer(
            "buffer length must be either 4/8 to convert from f64".into(),
        )),
    }
}

pub(super) struct FormulaEnvCollector<'a, T> {
    p_variables: &'a [NamedValue<NodeId>],
    constants: &'a [NamedValue<T>],
    expressions: &'a [NamedValue<Expr>],
    var_env: HashMap<&'a str, Cow<'a, Expr>>,
}

impl<'a, T: Copy + Into<Expr>> FormulaEnvCollector<'a, T> {
    pub(super) fn new(
        p_variables: &'a [NamedValue<NodeId>],
        constants: &'a [NamedValue<T>],
        expressions: &'a [NamedValue<Expr>],
    ) -> Self {
        Self {
            p_variables,
            constants,
            expressions,
            var_env: HashMap::new(),
        }
    }
    pub(super) fn collect<U: ValueStore, S: CacheStore>(
        mut self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<U, S>,
    ) -> GenApiResult<HashMap<&'a str, Cow<'a, Expr>>> {
        // Collect variables.
        self.collect_variables(device, store, cx)?;

        // Collect constatns.
        for constant in self.constants {
            let name = constant.name();
            let value: Expr = (constant.value()).into();
            self.var_env.insert(name, Cow::Owned(value));
        }

        // Collect expressions.
        for expr in self.expressions {
            let name = expr.name();
            let value = expr.value_ref();
            self.var_env.insert(name, Cow::Borrowed(value));
        }

        Ok(self.var_env)
    }

    pub(super) fn insert<U: ValueStore, S: CacheStore>(
        &mut self,
        name: &'a str,
        nid: NodeId,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<U, S>,
    ) -> GenApiResult<()> {
        let expr = expr_from_nid(nid, device, store, cx)?;
        self.insert_imm(name, expr);
        Ok(())
    }

    pub(super) fn insert_imm(&mut self, name: &'a str, imm: impl Into<Expr>) {
        self.var_env.insert(name, Cow::Owned(imm.into()));
    }

    pub(super) fn is_readable<U: ValueStore, S: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<U, S>,
    ) -> GenApiResult<bool> {
        let mut res = true;
        for variable in self.p_variables {
            res &= is_nid_readable(variable.value(), device, store, cx)?;
        }
        Ok(res)
    }

    fn collect_variables<U: ValueStore, S: CacheStore>(
        &mut self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<U, S>,
    ) -> GenApiResult<()> {
        for variable in self.p_variables {
            let name = variable.name();
            let nid = variable.value();
            let expr = VariableKind::from_str(name)?.get_value(nid, device, store, cx)?;
            self.var_env.insert(name, Cow::Owned(expr));
        }
        Ok(())
    }
}

pub(super) enum Bound {
    Min,
    Max,
}

/// When IsLinear is absent, infer a fixed step only for affine formulas.
/// Constants and pVariables are held fixed during a single conversion.
pub(super) fn is_affine(formula: &Formula, expressions: &[NamedValue<Expr>]) -> bool {
    fn degree(expr: &Expr, expressions: &[NamedValue<Expr>], depth: usize) -> Option<u8> {
        match expr {
            Expr::Integer(_) | Expr::Float(_) => Some(0),
            Expr::Ident(name) if name == "TO" => Some(1),
            Expr::Ident(name) => match expressions.iter().find(|e| e.name() == name) {
                Some(e) => degree(e.value_ref(), expressions, depth.checked_sub(1)?),
                None => Some(0),
            },
            Expr::UnOp {
                kind: UnOpKind::Neg,
                expr,
            } => degree(expr, expressions, depth),
            Expr::BinOp { kind, lhs, rhs } => {
                let a = degree(lhs, expressions, depth)?;
                let b = degree(rhs, expressions, depth)?;
                match kind {
                    BinOpKind::Add | BinOpKind::Sub => Some(a.max(b)),
                    BinOpKind::Mul if a + b <= 1 => Some(a + b),
                    BinOpKind::Div if b == 0 => Some(a),
                    _ if a == 0 && b == 0 => Some(0),
                    _ => None,
                }
            }
            _ => None,
        }
    }
    degree(formula.expr(), expressions, expressions.len()) == Some(1)
}

/// Both converter kinds use the same raw values and formula environment.
/// Only the final conversion to the exposed numeric type differs.
pub(super) struct Conversion<'a, C> {
    pub source: NodeId,
    pub slope: Slope,
    pub formula: &'a Formula,
    pub collector: FormulaEnvCollector<'a, C>,
}

impl<C: Copy + Into<Expr>> Conversion<'_, C> {
    pub fn bound<T: ValueStore, U: CacheStore, N: PartialOrd>(
        self,
        bound: Bound,
        cast: fn(EvaluationResult) -> N,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<Option<N>> {
        // The extrema of a non-monotonic function can lie between the endpoints.
        let raw = match (self.slope, &bound) {
            (Slope::Varying, _) => return Ok(None),
            (Slope::Increasing, Bound::Max) | (Slope::Decreasing, Bound::Min) => {
                max_from_nid(self.source, device, store, cx)?
            }
            _ => min_from_nid(self.source, device, store, cx)?,
        };
        let mut env = self.collector.collect(device, store, cx)?;
        let formula = self.formula;
        let mut convert = |raw| {
            // Integer nodes without explicit limits use the full i64 range.
            // Evaluating e.g. -TO at i64::MIN would overflow before the cast.
            let raw = match raw {
                Expr::Integer(i @ (i64::MIN | i64::MAX)) => Expr::Float(i as f64),
                other => other,
            };
            env.insert("TO", Cow::Owned(raw));
            formula.eval(&env).map(cast)
        };
        let a = convert(raw)?;
        if self.slope != Slope::Automatic {
            return Ok(Some(a));
        }
        let b = convert(max_from_nid(self.source, device, store, cx)?)?;
        Ok(Some(match bound {
            Bound::Min if b < a => b,
            Bound::Max if b > a => b,
            _ => a,
        }))
    }

    pub fn adjacent_values<T: ValueStore, U: CacheStore>(
        self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<Option<(EvaluationResult, EvaluationResult)>> {
        let Some(step) = inc_from_nid(self.source, device, store, cx)? else {
            return Ok(None);
        };
        // An affine step does not depend on the offset. Avoid overflow or
        // loss of precision when the source has no lower bound.
        let start = match min_from_nid(self.source, device, store, cx)? {
            Expr::Integer(i64::MIN) => Expr::Integer(0),
            Expr::Float(f64::MIN) => Expr::Float(0.0),
            other => other,
        };
        // Keep the source type until after evaluation. An integer converter can
        // scale a fractional step, and a float converter can read a 64-bit integer.
        let next = match (&start, step) {
            (Expr::Integer(a), Expr::Integer(b)) if b > 0 => {
                let Some(next) = a.checked_add(b) else {
                    return Ok(None);
                };
                Expr::Integer(next)
            }
            (Expr::Float(a), Expr::Float(b)) if b > 0.0 => Expr::Float(a + b),
            _ => return Ok(None),
        };
        let mut env = self.collector.collect(device, store, cx)?;
        env.insert("TO", Cow::Owned(start));
        let first = self.formula.eval(&env)?;
        env.insert("TO", Cow::Owned(next));
        Ok(Some((first, self.formula.eval(&env)?)))
    }
}

pub(super) fn inc_mode_from_nid(nid: NodeId, store: &impl NodeStore) -> Option<IncrementMode> {
    if let Some(node) = nid.as_iinteger_kind(store) {
        node.inc_mode(store)
    } else {
        nid.as_ifloat_kind(store)?.inc_mode(store)
    }
}

fn min_from_nid<T, U>(
    nid: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<Expr>
where
    T: ValueStore,
    U: CacheStore,
{
    if let Some(node) = nid.as_iinteger_kind(store) {
        node.min(device, store, cx).map(Into::into)
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.min(device, store, cx).map(Into::into)
    } else {
        Err(invalid_p_variable_nid(nid, store))
    }
}

fn max_from_nid<T, U>(
    nid: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<Expr>
where
    T: ValueStore,
    U: CacheStore,
{
    if let Some(node) = nid.as_iinteger_kind(store) {
        node.max(device, store, cx).map(Into::into)
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.max(device, store, cx).map(Into::into)
    } else {
        Err(invalid_p_variable_nid(nid, store))
    }
}

fn inc_from_nid<T, U>(
    nid: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<Option<Expr>>
where
    T: ValueStore,
    U: CacheStore,
{
    if let Some(node) = nid.as_iinteger_kind(store) {
        node.inc(device, store, cx).map(|inc| inc.map(Into::into))
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.inc(device, store, cx).map(|inc| inc.map(Into::into))
    } else {
        Err(invalid_p_variable_nid(nid, store))
    }
}

fn invalid_p_variable_nid(nid: NodeId, store: &impl NodeStore) -> GenApiError {
    GenApiError::invalid_node(format!("invalid `pVariable: {}`", nid.name(store)).into())
}

#[derive(Debug)]
enum VariableKind<'a> {
    Value,
    Min,
    Max,
    Inc,
    Enum(&'a str),
}

impl<'a> VariableKind<'a> {
    fn from_str(s: &'a str) -> GenApiResult<Self> {
        let split: Vec<&'a str> = s.splitn(3, '.').collect();
        Ok(match split.as_slice() {
            [_] | [_, "Value"] => Self::Value,
            [_, "Min"] => Self::Min,
            [_, "Max"] => Self::Max,
            [_, "Inc"] => Self::Inc,
            [_, "Enum", name] => Self::Enum(name),
            _ => {
                return Err(GenApiError::invalid_node(
                    format!("invalid `pVariable`: {s}").into(),
                ))
            }
        })
    }

    fn get_value<T: ValueStore, U: CacheStore>(
        self,
        nid: NodeId,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<Expr> {
        let expr: Expr = match self {
            Self::Value => expr_from_nid(nid, device, store, cx)?,
            Self::Min => min_from_nid(nid, device, store, cx)?,
            Self::Max => max_from_nid(nid, device, store, cx)?,
            Self::Inc => inc_from_nid(nid, device, store, cx)?
                .ok_or_else(|| invalid_p_variable_nid(nid, store))?,
            Self::Enum(name) => {
                if let Some(node) = nid.as_ienumeration_kind(store) {
                    node.entry_by_symbolic(name, store)
                        .ok_or_else(|| invalid_p_variable_nid(nid, store))
                        .map(|nid| nid.expect_enum_entry(store).unwrap())?
                        .value()
                        .into()
                } else {
                    return Err(invalid_p_variable_nid(nid, store));
                }
            }
        };

        Ok(expr)
    }
}

pub(super) fn is_nid_readable<T: ValueStore, U: CacheStore>(
    nid: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<bool> {
    Ok(if let Some(node) = nid.as_iinteger_kind(store) {
        node.is_readable(device, store, cx)?
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.is_readable(device, store, cx)?
    } else if let Some(node) = nid.as_iboolean_kind(store) {
        node.is_readable(device, store, cx)?
    } else if let Some(node) = nid.as_ienumeration_kind(store) {
        node.is_readable(device, store, cx)?
    } else {
        return Err(GenApiError::invalid_node(
            format!("{}`", nid.name(store)).into(),
        ));
    })
}

pub(super) fn is_nid_writable<T: ValueStore, U: CacheStore>(
    nid: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<bool> {
    Ok(if let Some(node) = nid.as_iinteger_kind(store) {
        node.is_writable(device, store, cx)?
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.is_writable(device, store, cx)?
    } else if let Some(node) = nid.as_iboolean_kind(store) {
        node.is_writable(device, store, cx)?
    } else if let Some(node) = nid.as_ienumeration_kind(store) {
        node.is_writable(device, store, cx)?
    } else {
        return Err(GenApiError::invalid_node(
            format!("{}`", nid.name(store)).into(),
        ));
    })
}

pub(super) fn set_eval_result<T: ValueStore, U: CacheStore>(
    nid: NodeId,
    result: EvaluationResult,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<()> {
    if let Some(node) = nid.as_iinteger_kind(store) {
        node.set_value(result.as_integer(), device, store, cx)?
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.set_value(result.as_float(), device, store, cx)?
    } else if let Some(node) = nid.as_iboolean_kind(store) {
        node.set_value(result.as_bool(), device, store, cx)?
    } else if let Some(node) = nid.as_ienumeration_kind(store) {
        node.set_entry_by_value(result.as_integer(), device, store, cx)?
    } else {
        return Err(GenApiError::invalid_node(
            format!("{}`", nid.name(store)).into(),
        ));
    }
    Ok(())
}

fn expr_from_nid<T: ValueStore, U: CacheStore>(
    nid: NodeId,
    device: &mut impl Device,
    store: &impl NodeStore,
    cx: &mut ValueCtxt<T, U>,
) -> GenApiResult<Expr> {
    Ok(if let Some(node) = nid.as_iinteger_kind(store) {
        node.value(device, store, cx)?.into()
    } else if let Some(node) = nid.as_ifloat_kind(store) {
        node.value(device, store, cx)?.into()
    } else if let Some(node) = nid.as_iboolean_kind(store) {
        node.value(device, store, cx)?.into()
    } else if let Some(node) = nid.as_ienumeration_kind(store) {
        node.current_entry(device, store, cx)
            .map(|nid| nid.expect_enum_entry(store).unwrap())?
            .numeric_value()
            .into()
    } else {
        return Err(GenApiError::invalid_node(
            format!("{}`", nid.name(store)).into(),
        ));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bytes_from_float() {
        let mut f32_output = vec![0; 4];
        let mut f64_output = vec![0; 8];

        let value = 1024.0f64;

        bytes_from_float(value, &mut f32_output, Endianness::BE).unwrap();
        bytes_from_float(value, &mut f64_output, Endianness::BE).unwrap();

        bytes_from_float(value, &mut f32_output, Endianness::LE).unwrap();
        bytes_from_float(value, &mut f64_output, Endianness::LE).unwrap();

        assert!(bytes_from_float(value, &mut [], Endianness::LE).is_err());
    }
}
