//! Dependency-graph (`ComputeDag`) incremental recomputation (`Update`),
//! distinguishing local vs global (`Rank`/`ZScore`/`WeightedMean`/`OlsRegression`)
//! dependencies, cycle detection, auto-switch to full recompute, and `verify_against_full`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use pagesift_graph::norm::normalize_field_key;
use pagesift_graph::resolve::detect_dependency_cycle;
use pagesift_store::{ComputeStore, StoreWriteOp};
use serde::{Deserialize, Serialize};

use crate::ComputeError;
use crate::calc::{evaluate_calc, make_series_point, persist_calc_artifact};
use crate::types::{
    AlignedInputSeries, CalcArtifact, CalcOp, CalcRequest, CalendarKind, ComputeUnit, FlowKind,
    MissingPolicy, PrecisionSpec, SeriesPoint,
};

// [策略] 当受影响脏节点占比达到 65% 时自动切换为全量重算（避免增量调度开销超过重算收益）
const AUTO_FULL_RECOMPUTE_RATIO: f64 = 0.65;

/// Whether a node depends only on its explicit elementwise inputs (`Local`)
/// or on an aggregate/cross-sectional population (`Global`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DependencyKind {
    Local,
    Global,
}

impl DependencyKind {
    pub fn for_op(op: &CalcOp) -> Self {
        match op {
            CalcOp::Rank { .. }
            | CalcOp::ZScoreNormalize
            | CalcOp::WeightedMean
            | CalcOp::OlsRegression { .. } => Self::Global,
            _ => Self::Local,
        }
    }
}

/// Persisted DAG node definition (`kdep`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagNode {
    pub node_id: String,
    pub formula_id: String,
    pub op: CalcOp,
    pub dep_kind: DependencyKind,
    pub input_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_version: Option<u64>,
    pub unit: ComputeUnit,
    pub precision: PrecisionSpec,
    pub missing_policy: MissingPolicy,
    #[serde(default)]
    pub weights: Vec<f64>,
    #[serde(default)]
    pub skip_align_check: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_artifact: Option<CalcArtifact>,
    #[serde(default = "default_dirty")]
    pub dirty: bool,
}

fn default_dirty() -> bool {
    true
}

impl DagNode {
    pub fn new(
        node_id: impl Into<String>,
        op: CalcOp,
        input_ids: Vec<String>,
        unit: ComputeUnit,
    ) -> Self {
        let dep_kind = DependencyKind::for_op(&op);
        let id = node_id.into();
        Self {
            formula_id: format!("dag:{id}"),
            node_id: id,
            op,
            dep_kind,
            input_ids,
            recipe_id: None,
            recipe_version: None,
            unit,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            weights: Vec::new(),
            skip_align_check: false,
            cached_artifact: None,
            dirty: true,
        }
    }
}

/// Input or schema delta applied to `ComputeDag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "deltaKind", rename_all = "camelCase")]
pub enum ComputeInputDelta {
    InputAdded {
        series_id: String,
        series: AlignedInputSeries,
    },
    InputModified {
        series_id: String,
        series: AlignedInputSeries,
    },
    InputRetracted {
        series_id: String,
    },
    InputRevised {
        series_id: String,
        new_revision: u64,
        series: AlignedInputSeries,
    },
    RecipeVersionBumped {
        recipe_id: String,
        new_version: u64,
    },
    NoOpVerify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StrategyUsed {
    Incremental,
    AutoFullRecompute,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateOutcome {
    pub strategy: StrategyUsed,
    pub recomputed_nodes: Vec<String>,
    pub cache_hits: Vec<String>,
    pub dirty_ratio: f64,
    pub verified_against_full: bool,
    pub max_verification_delta: f64,
    pub outputs: BTreeMap<String, CalcArtifact>,
}

/// Persistent computational dependency graph.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputeDag {
    pub inputs: BTreeMap<String, AlignedInputSeries>,
    pub nodes: BTreeMap<String, DagNode>,
}

impl ComputeDag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_input(&mut self, series: AlignedInputSeries) {
        self.inputs.insert(series.series_id.clone(), series);
    }

    /// Insert or update a DAG node after verifying no dependency cycle is introduced.
    pub fn add_node(&mut self, mut node: DagNode) -> Result<(), ComputeError> {
        let proposed_parents: Vec<String> = node
            .input_ids
            .iter()
            .filter(|id| *id == &node.node_id || self.nodes.contains_key(*id))
            .cloned()
            .collect();
        if let Some(cycle) = detect_dependency_cycle(&node.node_id, &proposed_parents, |id| {
            self.nodes
                .get(id)
                .map(|n| n.input_ids.clone())
                .unwrap_or_default()
        }) {
            return Err(ComputeError::CycleDetected(cycle.join(" -> ")));
        }
        node.dirty = true;
        let id = node.node_id.clone();
        self.nodes.insert(id.clone(), node);
        self.propagate_dirty_from(&[id]);
        Ok(())
    }

    /// Apply an input or recipe delta and return the set of marked dirty node IDs.
    pub fn apply_delta(&mut self, delta: &ComputeInputDelta) -> Result<Vec<String>, ComputeError> {
        let mut seeds = Vec::new();

        match delta {
            ComputeInputDelta::InputAdded { series_id, series } => {
                let norm_metric = normalize_field_key(&series.metric_key);
                let mut s = series.clone();
                s.series_id = series_id.clone();
                self.inputs.insert(series_id.clone(), s);
                for (nid, node) in &mut self.nodes {
                    let explicitly_referenced = node.input_ids.iter().any(|id| id == series_id);
                    let global_metric_match = node.dep_kind == DependencyKind::Global
                        && node.input_ids.iter().any(|id| {
                            self.inputs.get(id).is_some_and(|existing| {
                                normalize_field_key(&existing.metric_key) == norm_metric
                            })
                        });
                    if global_metric_match && !explicitly_referenced {
                        node.input_ids.push(series_id.clone());
                    }
                    if explicitly_referenced || global_metric_match {
                        node.dirty = true;
                        seeds.push(nid.clone());
                    }
                }
            }
            ComputeInputDelta::InputModified { series_id, series } => {
                let mut s = series.clone();
                s.series_id = series_id.clone();
                self.inputs.insert(series_id.clone(), s);
                for (nid, node) in &mut self.nodes {
                    if node.input_ids.iter().any(|id| id == series_id) {
                        node.dirty = true;
                        seeds.push(nid.clone());
                    }
                }
            }
            ComputeInputDelta::InputRevised {
                series_id,
                new_revision,
                series,
            } => {
                let mut s = series.clone();
                s.series_id = series_id.clone();
                for pt in &mut s.points {
                    pt.revision = *new_revision;
                }
                self.inputs.insert(series_id.clone(), s);
                for (nid, node) in &mut self.nodes {
                    if node.input_ids.iter().any(|id| id == series_id) {
                        node.dirty = true;
                        seeds.push(nid.clone());
                    }
                }
            }
            ComputeInputDelta::InputRetracted { series_id } => {
                self.inputs.remove(series_id);
                for (nid, node) in &mut self.nodes {
                    if node.input_ids.iter().any(|id| id == series_id) {
                        if node.dep_kind == DependencyKind::Global && node.input_ids.len() > 1 {
                            node.input_ids.retain(|id| id != series_id);
                        }
                        node.dirty = true;
                        seeds.push(nid.clone());
                    }
                }
            }
            ComputeInputDelta::RecipeVersionBumped {
                recipe_id,
                new_version,
            } => {
                for (nid, node) in &mut self.nodes {
                    if node.recipe_id.as_deref() == Some(recipe_id.as_str()) {
                        node.recipe_version = Some(*new_version);
                        node.dirty = true;
                        seeds.push(nid.clone());
                    }
                }
            }
            ComputeInputDelta::NoOpVerify => {}
        }

        let all_dirty = self.propagate_dirty_from(&seeds);
        Ok(all_dirty)
    }

    fn propagate_dirty_from(&mut self, seeds: &[String]) -> Vec<String> {
        let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (nid, node) in &self.nodes {
            for dep in &node.input_ids {
                if self.nodes.contains_key(dep) {
                    adj.entry(dep.clone()).or_default().push(nid.clone());
                }
            }
        }
        let mut queue: VecDeque<String> = seeds.iter().cloned().collect();
        let mut marked: BTreeSet<String> = seeds.iter().cloned().collect();
        while let Some(cur) = queue.pop_front() {
            if let Some(node) = self.nodes.get_mut(&cur) {
                node.dirty = true;
            }
            if let Some(children) = adj.get(&cur) {
                for child in children {
                    if marked.insert(child.clone()) {
                        queue.push_back(child.clone());
                    }
                }
            }
        }
        marked.into_iter().collect()
    }

    /// Compute topological order of all registered `DagNode`s.
    pub fn topological_order(&self) -> Result<Vec<String>, ComputeError> {
        let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
        let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for (nid, node) in &self.nodes {
            indegree.entry(nid.clone()).or_insert(0);
            for dep in &node.input_ids {
                if self.nodes.contains_key(dep) {
                    *indegree.entry(nid.clone()).or_insert(0) += 1;
                    children.entry(dep.clone()).or_default().push(nid.clone());
                }
            }
        }

        let mut ready: BTreeSet<String> = indegree
            .iter()
            .filter_map(|(id, deg)| (*deg == 0).then_some(id.clone()))
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());

        while let Some(id) = ready.pop_first() {
            order.push(id.clone());
            if let Some(deps) = children.get(&id) {
                for child in deps {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            ready.insert(child.clone());
                        }
                    }
                }
            }
        }

        if order.len() != self.nodes.len() {
            let stuck = self
                .nodes
                .keys()
                .find(|k| !order.contains(k))
                .cloned()
                .unwrap_or_else(|| "unknown".to_owned());
            return Err(ComputeError::CycleDetected(stuck));
        }
        Ok(order)
    }

    /// Evaluate dirty nodes incrementally (or full recompute when `dirty_ratio` is high),
    /// optionally verifying every output against an independent full recompute.
    pub fn evaluate_dag(
        &mut self,
        verify_against_full: bool,
        store: Option<&ComputeStore<'_>>,
    ) -> Result<UpdateOutcome, ComputeError> {
        let order = self.topological_order()?;
        let total = order.len().max(1);
        let dirty_count = order
            .iter()
            .filter(|id| {
                self.nodes
                    .get(*id)
                    .is_none_or(|n| n.dirty || n.cached_artifact.is_none())
            })
            .count();
        let dirty_ratio = dirty_count as f64 / total as f64;
        let force_full = dirty_ratio >= AUTO_FULL_RECOMPUTE_RATIO && dirty_count == total;
        let strategy = if dirty_ratio >= AUTO_FULL_RECOMPUTE_RATIO {
            StrategyUsed::AutoFullRecompute
        } else {
            StrategyUsed::Incremental
        };

        let mut recomputed_nodes = Vec::new();
        let mut cache_hits = Vec::new();
        let mut outputs: BTreeMap<String, CalcArtifact> = BTreeMap::new();

        for nid in &order {
            let node_snapshot = self.nodes.get(nid).unwrap().clone();
            let needs_eval = force_full
                || strategy == StrategyUsed::AutoFullRecompute
                || node_snapshot.dirty
                || node_snapshot.cached_artifact.is_none();

            if !needs_eval && let Some(cached) = node_snapshot.cached_artifact.clone() {
                cache_hits.push(nid.clone());
                outputs.insert(nid.clone(), cached);
                continue;
            }

            let mut art = self.eval_single_node(&node_snapshot, &outputs)?;
            if let Some(st) = store {
                persist_calc_artifact(st, &mut art)?;
            }
            if let Some(slot) = self.nodes.get_mut(nid) {
                slot.cached_artifact = Some(art.clone());
                slot.dirty = false;
            }
            recomputed_nodes.push(nid.clone());
            outputs.insert(nid.clone(), art);
        }

        let mut max_delta = 0.0f64;
        if verify_against_full {
            let mut full_dag = self.clone();
            for node in full_dag.nodes.values_mut() {
                node.dirty = true;
                node.cached_artifact = None;
            }
            let full_outcome = full_dag.evaluate_dag(false, None)?;
            for nid in &order {
                let inc_art = outputs.get(nid).ok_or_else(|| {
                    ComputeError::IncompleteSeries(format!("missing incremental output '{nid}'"))
                })?;
                let full_art = full_outcome.outputs.get(nid).ok_or_else(|| {
                    ComputeError::IncompleteSeries(format!("missing full output '{nid}'"))
                })?;
                let prec = self.nodes.get(nid).map(|n| n.precision).unwrap_or_default();
                if inc_art.values.len() != full_art.values.len() {
                    return Err(ComputeError::IncrementalMismatch {
                        delta: f64::INFINITY,
                        tol: prec.abs_tol,
                    });
                }
                for (&iv, &fv) in inc_art.values.iter().zip(&full_art.values) {
                    let d = (iv - fv).abs();
                    if d > max_delta {
                        max_delta = d;
                    }
                    if !prec.within_tol(iv, fv) {
                        return Err(ComputeError::IncrementalMismatch {
                            delta: d,
                            tol: prec.tol_for(fv),
                        });
                    }
                }
            }
        }

        if let Some(st) = store {
            persist_dag(st, self)?;
        }

        Ok(UpdateOutcome {
            strategy,
            recomputed_nodes,
            cache_hits,
            dirty_ratio,
            verified_against_full: verify_against_full,
            max_verification_delta: max_delta,
            outputs,
        })
    }

    fn eval_single_node(
        &self,
        node: &DagNode,
        produced: &BTreeMap<String, CalcArtifact>,
    ) -> Result<CalcArtifact, ComputeError> {
        let has_raw_leaf = node.input_ids.iter().any(|id| self.inputs.contains_key(id));
        let mut req_inputs = Vec::with_capacity(node.input_ids.len());
        for dep_id in &node.input_ids {
            if let Some(series) = self.inputs.get(dep_id) {
                req_inputs.push(series.clone());
            } else if let Some(up_art) = produced.get(dep_id) {
                let hints = self.derived_series_hints(dep_id, up_art, has_raw_leaf);
                req_inputs.push(artifact_to_input_series(dep_id, up_art, &hints));
            } else {
                return Err(ComputeError::IncompleteSeries(format!(
                    "DAG node '{}' missing input '{}'",
                    node.node_id, dep_id
                )));
            }
        }

        let req = CalcRequest {
            calc_id: node.node_id.clone(),
            formula_id: node.formula_id.clone(),
            op: node.op.clone(),
            inputs: req_inputs,
            weights: node.weights.clone(),
            matrix_lhs: None,
            matrix_rhs: None,
            precision: node.precision,
            missing_policy: node.missing_policy,
            correlation: 0.0,
            skip_align_check: node.skip_align_check,
        };
        evaluate_calc(&req)
    }

    fn collect_leaf_inputs<'a>(
        &'a self,
        node_id: &str,
        visited: &mut BTreeSet<String>,
        out: &mut Vec<&'a AlignedInputSeries>,
    ) {
        if !visited.insert(node_id.to_owned()) {
            return;
        }
        if let Some(series) = self.inputs.get(node_id) {
            out.push(series);
            return;
        }
        if let Some(up) = self.nodes.get(node_id) {
            for dep in &up.input_ids {
                self.collect_leaf_inputs(dep, visited, out);
            }
        }
    }

    fn derived_series_hints(
        &self,
        dep_id: &str,
        up_art: &CalcArtifact,
        has_raw_leaf: bool,
    ) -> DerivedSeriesHints {
        let mut leaves = Vec::new();
        let mut visited = BTreeSet::new();
        self.collect_leaf_inputs(dep_id, &mut visited, &mut leaves);

        let mut entities: BTreeSet<String> = BTreeSet::new();
        let mut first_entity: Option<String> = None;
        let mut metrics: BTreeSet<String> = BTreeSet::new();
        let mut first_metric: Option<String> = None;
        let mut first_calendar: Option<CalendarKind> = None;
        let mut mixed_calendar = false;
        let mut all_forecast = !leaves.is_empty();
        let mut all_allow_forecast = !leaves.is_empty();

        for leaf in &leaves {
            let norm_e = leaf.entity_id.trim().to_ascii_lowercase();
            if !norm_e.is_empty() {
                if first_entity.is_none() {
                    first_entity = Some(leaf.entity_id.clone());
                }
                entities.insert(norm_e);
            }
            let norm_m = normalize_field_key(&leaf.metric_key);
            if !norm_m.is_empty() {
                if first_metric.is_none() {
                    first_metric = Some(leaf.metric_key.clone());
                }
                metrics.insert(norm_m);
            }
            all_allow_forecast &= leaf.allow_forecast;
            for pt in &leaf.points {
                match first_calendar {
                    None => first_calendar = Some(pt.calendar),
                    Some(fc) if fc != pt.calendar => mixed_calendar = true,
                    _ => {}
                }
                if pt.flow != FlowKind::Forecast {
                    all_forecast = false;
                }
            }
        }

        let entity_id = if entities.len() == 1 {
            first_entity.unwrap_or_else(|| "dag:derived".to_owned())
        } else {
            "dag:derived".to_owned()
        };

        let is_default_formula = up_art.lineage.formula_id == format!("dag:{dep_id}");
        let metric_key = if !is_default_formula {
            up_art.lineage.formula_id.clone()
        } else if has_raw_leaf && metrics.len() == 1 {
            first_metric.unwrap_or_else(|| "dag:derived".to_owned())
        } else {
            "dag:derived".to_owned()
        };

        let calendar = if !mixed_calendar {
            first_calendar.unwrap_or(CalendarKind::Calendar)
        } else {
            CalendarKind::Calendar
        };

        let (flow, allow_forecast) = if all_forecast && leaves.iter().any(|l| !l.points.is_empty())
        {
            (FlowKind::Forecast, all_allow_forecast)
        } else {
            (FlowKind::PeriodStandalone, false)
        };

        DerivedSeriesHints {
            entity_id,
            metric_key,
            calendar,
            flow,
            allow_forecast,
        }
    }
}

struct DerivedSeriesHints {
    entity_id: String,
    metric_key: String,
    calendar: CalendarKind,
    flow: FlowKind,
    allow_forecast: bool,
}

fn artifact_to_input_series(
    node_id: &str,
    art: &CalcArtifact,
    hints: &DerivedSeriesHints,
) -> AlignedInputSeries {
    let template_ev = art
        .lineage
        .evidence_refs
        .first()
        .cloned()
        .unwrap_or_else(|| pagesift_graph::resolve::EvidenceRef {
            evidence_id: format!("ev_{node_id}"),
            epistemic_kind: art.lineage.epistemic,
            polarity: pagesift_graph::resolve::EvidencePolarity::Supports,
            unit_id: node_id.to_owned(),
            revision_id: format!("v{}", art.version),
            content_hash: String::new(),
            doc_id: node_id.to_owned(),
            resource_key: node_id.to_owned(),
            source_url: String::new(),
            origin_root: format!("dag:{node_id}"),
            origin_independent: true,
            byte_start: 0,
            byte_end: 0,
            page_number: None,
            heading_path: Vec::new(),
            observed_at_ms: 0,
            valid_from: None,
            valid_until: None,
            unit_status: pagesift_graph::context::UnitStatus::Active,
            excerpt: String::new(),
            explicitly_cited: true,
            match_reason: "dag_upstream".to_owned(),
        });

    let points: Vec<SeriesPoint> = art
        .values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let lbl = art
                .labels
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("p{i}"));
            let se = art.std_errs.get(i).copied().flatten();
            let iv = art.intervals.get(i).copied().flatten();
            make_series_point(
                (i as u64) + 1,
                lbl,
                hints.calendar,
                hints.flow,
                Some(v),
                se,
                iv,
                template_ev.clone(),
                art.version,
            )
        })
        .collect();

    AlignedInputSeries {
        series_id: node_id.to_owned(),
        entity_id: hints.entity_id.clone(),
        metric_key: hints.metric_key.clone(),
        unit: art.lineage.unit.clone(),
        points,
        max_missing_rate: None,
        fx_rates: BTreeMap::new(),
        allow_ytd_differencing: false,
        allow_forecast: hints.allow_forecast,
    }
}

/// Persist `ComputeDag` nodes and inputs into `ComputeStore` (`kdep` tags).
pub fn persist_dag(store: &ComputeStore<'_>, dag: &ComputeDag) -> Result<(), ComputeError> {
    let mut ops = Vec::new();
    for (nid, node) in &dag.nodes {
        let payload = serde_json::to_vec(node)
            .map_err(|e| ComputeError::InvalidInput(format!("serialize DagNode: {e}")))?;
        ops.push(StoreWriteOp::Put {
            tag: "kdep".to_owned(),
            parts: vec!["node".to_owned(), nid.clone()],
            payload,
        });
    }
    for (sid, input) in &dag.inputs {
        let payload = serde_json::to_vec(input)
            .map_err(|e| ComputeError::InvalidInput(format!("serialize DagInput: {e}")))?;
        ops.push(StoreWriteOp::Put {
            tag: "kdep".to_owned(),
            parts: vec!["input".to_owned(), sid.clone()],
            payload,
        });
    }
    store.commit_batch(&ops)?;
    Ok(())
}

/// Reconstruct a persisted `ComputeDag` from `ComputeStore` (`kdep`).
pub fn load_dag(store: &ComputeStore<'_>) -> Result<ComputeDag, ComputeError> {
    let mut dag = ComputeDag::new();
    for parts in store.list_parts("kdep", &["node"])? {
        if let Some(nid) = parts.get(1)
            && let Some(raw) = store.get_raw("kdep", &["node", nid])?
        {
            let node: DagNode = serde_json::from_slice(&raw)
                .map_err(|e| ComputeError::InvalidInput(format!("decode DagNode: {e}")))?;
            dag.nodes.insert(nid.clone(), node);
        }
    }
    for parts in store.list_parts("kdep", &["input"])? {
        if let Some(sid) = parts.get(1)
            && let Some(raw) = store.get_raw("kdep", &["input", sid])?
        {
            let input: AlignedInputSeries = serde_json::from_slice(&raw)
                .map_err(|e| ComputeError::InvalidInput(format!("decode DagInput: {e}")))?;
            dag.inputs.insert(sid.clone(), input);
        }
    }
    Ok(dag)
}
