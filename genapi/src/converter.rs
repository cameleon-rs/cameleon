/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{
    elem_type::{DisplayNotation, FloatRepresentation, NamedValue, Slope},
    formula::{EvaluationResult, Expr, Formula},
    interface::{IFloat, INode, IncrementMode},
    node_base::{NodeAttributeBase, NodeBase, NodeElementBase},
    store::{CacheStore, NodeId, NodeStore, ValueStore},
    utils, Device, GenApiError, GenApiResult, ValueCtxt,
};

#[derive(Debug, Clone)]
pub struct ConverterNode {
    pub(crate) attr_base: NodeAttributeBase,
    pub(crate) elem_base: NodeElementBase,

    pub(crate) streamable: bool,
    pub(crate) p_variables: Vec<NamedValue<NodeId>>,
    pub(crate) constants: Vec<NamedValue<f64>>,
    pub(crate) expressions: Vec<NamedValue<Expr>>,
    pub(crate) formula_to: Formula,
    pub(crate) formula_from: Formula,
    pub(crate) p_value: NodeId,
    pub(crate) unit: Option<String>,
    pub(crate) representation: FloatRepresentation,
    pub(crate) display_notation: DisplayNotation,
    pub(crate) display_precision: i64,
    pub(crate) slope: Slope,
    pub(crate) is_linear: Option<bool>,
}

impl ConverterNode {
    #[must_use]
    pub fn p_variables(&self) -> &[NamedValue<NodeId>] {
        &self.p_variables
    }

    #[must_use]
    pub fn constants(&self) -> &[NamedValue<f64>] {
        &self.constants
    }

    #[must_use]
    pub fn expressions(&self) -> &[NamedValue<Expr>] {
        &self.expressions
    }

    #[must_use]
    pub fn formula_to(&self) -> &Formula {
        &self.formula_to
    }

    #[must_use]
    pub fn formula_from(&self) -> &Formula {
        &self.formula_from
    }

    #[must_use]
    pub fn p_value(&self) -> NodeId {
        self.p_value
    }

    #[must_use]
    pub fn unit_elem(&self) -> Option<&str> {
        self.unit.as_deref()
    }

    #[must_use]
    pub fn representation_elem(&self) -> FloatRepresentation {
        self.representation
    }

    #[must_use]
    pub fn display_notation_elem(&self) -> DisplayNotation {
        self.display_notation
    }

    #[must_use]
    pub fn display_precision_elem(&self) -> i64 {
        self.display_precision
    }

    #[must_use]
    pub fn slope(&self) -> Slope {
        self.slope
    }

    #[must_use]
    pub fn is_linear(&self) -> bool {
        self.is_linear.unwrap_or_default()
    }

    fn conversion(&self) -> utils::Conversion<'_, f64> {
        utils::Conversion {
            source: self.p_value,
            slope: self.slope,
            formula: &self.formula_from,
            collector: utils::FormulaEnvCollector::new(
                &self.p_variables,
                &self.constants,
                &self.expressions,
            ),
        }
    }
}

impl INode for ConverterNode {
    fn node_base(&self) -> NodeBase<'_> {
        NodeBase::new(&self.attr_base, &self.elem_base)
    }

    fn streamable(&self) -> bool {
        self.streamable
    }
}

impl IFloat for ConverterNode {
    #[tracing::instrument(skip(self, device, store, cx),
                          level = "trace",
                          fields(node = store.name_by_id(self.node_base().id()).unwrap()))]
    fn value<T: ValueStore, U: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<f64> {
        let mut collector =
            utils::FormulaEnvCollector::new(&self.p_variables, &self.constants, &self.expressions);
        collector.insert("TO", self.p_value(), device, store, cx)?;
        let var_env = collector.collect(device, store, cx)?;

        let eval_result = self.formula_from.eval(&var_env)?;
        Ok(eval_result.as_float())
    }

    #[tracing::instrument(skip(self, device, store, cx),
                          level = "trace",
                          fields(node = store.name_by_id(self.node_base().id()).unwrap()))]
    fn set_value<T: ValueStore, U: CacheStore>(
        &self,
        value: f64,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<()> {
        cx.invalidate_cache_by(self.node_base().id());

        let mut collector =
            utils::FormulaEnvCollector::new(&self.p_variables, &self.constants, &self.expressions);
        collector.insert_imm("FROM", value);
        let var_env = collector.collect(device, store, cx)?;

        let eval_result = self.formula_to.eval(&var_env)?;
        utils::set_eval_result(self.p_value, eval_result, device, store, cx)?;
        Ok(())
    }

    fn min<T: ValueStore, U: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<f64> {
        Ok(self
            .conversion()
            .bound(
                utils::Bound::Min,
                EvaluationResult::as_float,
                device,
                store,
                cx,
            )?
            .unwrap_or(f64::MIN))
    }

    fn max<T: ValueStore, U: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<f64> {
        Ok(self
            .conversion()
            .bound(
                utils::Bound::Max,
                EvaluationResult::as_float,
                device,
                store,
                cx,
            )?
            .unwrap_or(f64::MAX))
    }

    fn inc_mode(&self, store: &impl NodeStore) -> Option<IncrementMode> {
        if self.slope == Slope::Varying
            || !self
                .is_linear
                .unwrap_or_else(|| utils::is_affine(&self.formula_from, &self.expressions))
        {
            return None;
        }
        utils::inc_mode_from_nid(self.p_value, store)
    }

    fn inc<T: ValueStore, U: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<Option<f64>> {
        if self.inc_mode(store).is_none() {
            return Ok(None);
        }
        let Some((a, b)) = self.conversion().adjacent_values(device, store, cx)? else {
            return Ok(None);
        };
        let step = match (a, b) {
            (EvaluationResult::Integer(a), EvaluationResult::Integer(b)) => a.abs_diff(b) as f64,
            _ => (b.as_float() - a.as_float()).abs(),
        };
        Ok((step.is_finite() && step > 0.0).then_some(step))
    }

    fn representation(&self, _: &impl NodeStore) -> FloatRepresentation {
        self.representation
    }

    fn unit(&self, _: &impl NodeStore) -> Option<&str> {
        self.unit_elem()
    }

    fn display_notation(&self, _: &impl NodeStore) -> DisplayNotation {
        self.display_notation
    }

    fn display_precision(&self, _: &impl NodeStore) -> i64 {
        self.display_precision
    }

    #[tracing::instrument(skip(self, store),
                          level = "trace",
                          fields(node = store.name_by_id(self.node_base().id()).unwrap()))]
    fn set_min<T: ValueStore, U: CacheStore>(
        &self,
        _: f64,
        _: &mut impl Device,
        store: &impl NodeStore,
        _: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<()> {
        Err(GenApiError::not_writable())
    }

    #[tracing::instrument(skip(self, store),
                          level = "trace",
                          fields(node = store.name_by_id(self.node_base().id()).unwrap()))]
    fn set_max<T: ValueStore, U: CacheStore>(
        &self,
        _: f64,
        _: &mut impl Device,
        store: &impl NodeStore,
        _: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<()> {
        Err(GenApiError::not_writable())
    }

    #[tracing::instrument(skip(self, device, store, cx),
                          level = "trace",
                          fields(node = store.name_by_id(self.node_base().id()).unwrap()))]
    fn is_readable<T: ValueStore, U: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<bool> {
        let collector =
            utils::FormulaEnvCollector::new(&self.p_variables, &self.constants, &self.expressions);
        Ok(self.elem_base.is_readable(device, store, cx)?
            && utils::is_nid_readable(self.p_value, device, store, cx)?
            && collector.is_readable(device, store, cx)?)
    }

    #[tracing::instrument(skip(self, device, store, cx),
                          level = "trace",
                          fields(node = store.name_by_id(self.node_base().id()).unwrap()))]
    fn is_writable<T: ValueStore, U: CacheStore>(
        &self,
        device: &mut impl Device,
        store: &impl NodeStore,
        cx: &mut ValueCtxt<T, U>,
    ) -> GenApiResult<bool> {
        let collector =
            utils::FormulaEnvCollector::new(&self.p_variables, &self.constants, &self.expressions);
        Ok(self.elem_base.is_writable(device, store, cx)?
            && utils::is_nid_writable(self.p_value, device, store, cx)?
            && collector.is_readable(device, store, cx)?) // Collector is needed to be readable to write a value.
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        builder::GenApiBuilder,
        interface::IncrementMode,
        prelude::{IFloat, IInteger},
        store::{DefaultCacheStore, DefaultNodeStore, DefaultValueStore, NodeStore},
        Device, ValueCtxt,
    };

    struct DummyDevice;

    impl Device for DummyDevice {
        fn read_mem(
            &mut self,
            _: i64,
            _: &mut [u8],
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            unreachable!()
        }

        fn write_mem(
            &mut self,
            _: i64,
            _: &[u8],
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            unreachable!()
        }
    }

    fn build(
        nodes: &str,
    ) -> (
        DefaultNodeStore,
        ValueCtxt<DefaultValueStore, DefaultCacheStore>,
    ) {
        let xml = format!(
            r#"
        <RegisterDescription
          ModelName="CameleonModel"
          VendorName="CameleonVendor"
          StandardNameSpace="None"
          SchemaMajorVersion="1"
          SchemaMinorVersion="1"
          SchemaSubMinorVersion="0"
          MajorVersion="1"
          MinorVersion="0"
          SubMinorVersion="0"
          ProductGuid="01234567-0123-0123-0123-0123456789ab"
          VersionGuid="76543210-3210-3210-3210-ba9876543210"
          xmlns="http://www.genicam.org/GenApi/Version_1_0">

            <Category Name="Root" NameSpace="Standard">
                <pFeature>Converted</pFeature>
            </Category>

            {nodes}
        </RegisterDescription>"#
        );
        let builder: GenApiBuilder = GenApiBuilder::default();
        let (_, store, cx) = builder.build(&xml).unwrap();
        (store, cx)
    }

    const RAW: &str = r#"
        <Integer Name="Raw">
            <Value>10</Value><Min>10</Min><Max>20</Max><Inc>2</Inc>
        </Integer>"#;

    #[test]
    fn converted_float_alias_inherits_integer_limits() {
        let (store, mut cx) = build(&format!(
            r#"
            {RAW}
            <Integer Name="Scale"><Value>3</Value></Integer>
            <Float Name="Alias"><pValue>Raw</pValue></Float>
            <Converter Name="Converted">
                <pVariable Name="Scale">Scale</pVariable>
                <FormulaTo>(FROM - 5) / Scale</FormulaTo>
                <FormulaFrom>TO * Scale + 5</FormulaFrom>
                <pValue>Alias</pValue>
            </Converter>"#
        ));
        let node = store
            .id_by_name("Converted")
            .unwrap()
            .expect_ifloat_kind(&store)
            .unwrap();
        assert_eq!(node.min(&mut DummyDevice, &store, &mut cx).unwrap(), 35.0);
        assert_eq!(node.max(&mut DummyDevice, &store, &mut cx).unwrap(), 65.0);
        assert_eq!(
            node.inc(&mut DummyDevice, &store, &mut cx).unwrap(),
            Some(6.0)
        );
        assert!(matches!(
            node.inc_mode(&store),
            Some(IncrementMode::FixedIncrement)
        ));
    }

    #[test]
    fn integer_bounds_follow_the_slope() {
        for (formula, slope, min, max) in [
            ("TO * 3 + 5", "Increasing", 35, 65),
            ("5 - TO * 3", "Decreasing", -55, -25),
            ("5 - TO * 3", "Automatic", -55, -25),
        ] {
            let (store, mut cx) = build(&format!(
                r#"
                {RAW}
                <IntConverter Name="Converted">
                    <FormulaTo>FROM</FormulaTo><FormulaFrom>{formula}</FormulaFrom>
                    <pValue>Raw</pValue><Slope>{slope}</Slope>
                </IntConverter>"#
            ));
            let node = store
                .id_by_name("Converted")
                .unwrap()
                .expect_iinteger_kind(&store)
                .unwrap();
            assert_eq!(node.min(&mut DummyDevice, &store, &mut cx).unwrap(), min);
            assert_eq!(node.max(&mut DummyDevice, &store, &mut cx).unwrap(), max);
            assert_eq!(
                node.inc(&mut DummyDevice, &store, &mut cx).unwrap(),
                Some(6)
            );
        }
    }

    #[test]
    fn explicit_float_limits_override_the_source() {
        let (store, mut cx) = build(&format!(
            r#"
            {RAW}
            <Float Name="Alias">
                <pValue>Raw</pValue><Min>12</Min><Max>16</Max><Inc>4</Inc>
            </Float>
            <Converter Name="Converted">
                <FormulaTo>20 - FROM</FormulaTo><FormulaFrom>20 - TO</FormulaFrom>
                <pValue>Alias</pValue>
            </Converter>"#
        ));
        let node = store
            .id_by_name("Converted")
            .unwrap()
            .expect_ifloat_kind(&store)
            .unwrap();
        assert_eq!(node.min(&mut DummyDevice, &store, &mut cx).unwrap(), 4.0);
        assert_eq!(node.max(&mut DummyDevice, &store, &mut cx).unwrap(), 8.0);
        assert_eq!(
            node.inc(&mut DummyDevice, &store, &mut cx).unwrap(),
            Some(4.0)
        );
    }

    #[test]
    fn integer_conversion_preserves_fractional_input_steps() {
        let (store, mut cx) = build(
            r#"
            <Float Name="Raw">
                <Value>1.5</Value><Min>1.5</Min><Max>4.5</Max><Inc>0.5</Inc>
            </Float>
            <IntConverter Name="Converted">
                <FormulaTo>FROM / 2</FormulaTo><FormulaFrom>TO * 2</FormulaFrom>
                <pValue>Raw</pValue>
            </IntConverter>"#,
        );
        let node = store
            .id_by_name("Converted")
            .unwrap()
            .expect_iinteger_kind(&store)
            .unwrap();
        assert_eq!(
            node.inc(&mut DummyDevice, &store, &mut cx).unwrap(),
            Some(1)
        );
    }

    #[test]
    fn unbounded_integer_can_be_negated() {
        let (store, mut cx) = build(
            r#"
            <Integer Name="Raw"><Value>10</Value></Integer>
            <IntConverter Name="Converted">
                <FormulaTo>-FROM</FormulaTo><FormulaFrom>-TO</FormulaFrom>
                <pValue>Raw</pValue>
            </IntConverter>"#,
        );
        let node = store
            .id_by_name("Converted")
            .unwrap()
            .expect_iinteger_kind(&store)
            .unwrap();
        assert_eq!(
            node.max(&mut DummyDevice, &store, &mut cx).unwrap(),
            i64::MAX
        );
        assert_eq!(
            node.inc(&mut DummyDevice, &store, &mut cx).unwrap(),
            Some(1)
        );
    }

    #[test]
    fn no_fixed_step_for_nonlinear_conversions_or_continuous_sources() {
        for (formula, source, linear) in [
            ("TO * TO", "Raw", ""),
            ("TO", "Raw", "<IsLinear>No</IsLinear>"),
            ("TO", "Continuous", "<IsLinear>Yes</IsLinear>"),
        ] {
            let (store, mut cx) = build(&format!(
                r#"
                {RAW}
                <Float Name="Continuous"><Value>1.0</Value></Float>
                <Converter Name="Converted">
                    <FormulaTo>FROM</FormulaTo><FormulaFrom>{formula}</FormulaFrom>
                    <pValue>{source}</pValue>{linear}
                </Converter>"#
            ));
            let node = store
                .id_by_name("Converted")
                .unwrap()
                .expect_ifloat_kind(&store)
                .unwrap();
            assert!(node.inc_mode(&store).is_none());
            assert_eq!(node.inc(&mut DummyDevice, &store, &mut cx).unwrap(), None);
        }
    }

    #[test]
    fn no_fixed_step_for_a_varying_slope() {
        let (store, mut cx) = build(&format!(
            r#"
            {RAW}
            <Converter Name="Converted">
                <FormulaTo>FROM</FormulaTo><FormulaFrom>(TO - 15) * (TO - 15)</FormulaFrom>
                <pValue>Raw</pValue><Slope>Varying</Slope>
            </Converter>"#
        ));
        let node = store
            .id_by_name("Converted")
            .unwrap()
            .expect_ifloat_kind(&store)
            .unwrap();
        assert_eq!(
            node.min(&mut DummyDevice, &store, &mut cx).unwrap(),
            f64::MIN
        );
        assert_eq!(
            node.max(&mut DummyDevice, &store, &mut cx).unwrap(),
            f64::MAX
        );
        assert_eq!(node.inc(&mut DummyDevice, &store, &mut cx).unwrap(), None);
        assert!(node.inc_mode(&store).is_none());
    }
}
