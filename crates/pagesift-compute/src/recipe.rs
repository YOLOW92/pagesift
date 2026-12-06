//! Versioned, parameterized analytical definitions (`Recipe`) persisted under `krec`.
//!
//! Supports parameter binding across entities/periods, applicability bound validation,
//! and dirty-marking of dependent DAG nodes when a recipe version is bumped.

use std::collections::BTreeMap;

use pagesift_graph::norm::normalize_field_key;
use pagesift_store::{ComputeStore, StoreWriteOp};
use serde::{Deserialize, Serialize};

use crate::ComputeError;
use crate::types::{
    AlignedInputSeries, CalcOp, CalcRequest, ComputeUnit, FlowKind, MissingPolicy, PrecisionSpec,
    short_id,
};
use crate::update::{ComputeDag, ComputeInputDelta, DagNode};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeInputSlot {
    pub slot_name: String,
    pub metric_key: String,
    pub expected_unit: ComputeUnit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_flow: Option<FlowKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_missing_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeStepTemplate {
    pub step_id: String,
    pub op: CalcOp,
    pub input_slots: Vec<String>,
    pub output_unit: ComputeUnit,
    #[serde(default)]
    pub weights: Vec<f64>,
    #[serde(default)]
    pub missing_policy: Option<MissingPolicy>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalcRecipe {
    pub recipe_id: String,
    pub version: u64,
    pub description: String,
    pub input_schema: Vec<RecipeInputSlot>,
    pub dag_template: Vec<RecipeStepTemplate>,
    pub default_precision: PrecisionSpec,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub applicability_bounds: BTreeMap<String, (f64, f64)>,
    #[serde(default)]
    pub validation_rules: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeRef {
    pub recipe_id: String,
    pub version: u64,
    pub digest: String,
    pub dirtied_dependents: Vec<String>,
}

impl CalcRecipe {
    pub fn digest(&self) -> String {
        let ver_s = self.version.to_string();
        let steps_s = format!("{:?}", self.dag_template);
        short_id("rcp", &[&self.recipe_id, &ver_s, &steps_s])
    }
}

/// Persist a versioned `CalcRecipe` under `krec` and mark any dependent `ComputeDag` nodes dirty
/// if the version was bumped.
pub fn save_recipe_and_mark_dirty(
    store: &ComputeStore<'_>,
    mut recipe: CalcRecipe,
    dag: &mut ComputeDag,
) -> Result<RecipeRef, ComputeError> {
    if recipe.recipe_id.trim().is_empty() {
        return Err(ComputeError::InvalidInput(
            "recipe_id cannot be empty".to_owned(),
        ));
    }
    let prev_latest = load_latest_recipe(store, &recipe.recipe_id)?;
    let bumped = match &prev_latest {
        Some(prev) => {
            if recipe.version <= prev.version {
                recipe.version = prev.version.saturating_add(1);
            }
            true
        }
        None => {
            if recipe.version == 0 {
                recipe.version = 1;
            }
            false
        }
    };

    let payload = serde_json::to_vec(&recipe)
        .map_err(|e| ComputeError::InvalidInput(format!("serialize CalcRecipe: {e}")))?;
    let ver_key = format!("{:020}", recipe.version);
    store.commit_batch(&[
        StoreWriteOp::Put {
            tag: "krec".to_owned(),
            parts: vec![recipe.recipe_id.clone(), ver_key],
            payload: payload.clone(),
        },
        StoreWriteOp::Put {
            tag: "krec".to_owned(),
            parts: vec![recipe.recipe_id.clone(), "latest".to_owned()],
            payload,
        },
    ])?;

    let dirtied_dependents = if bumped {
        dag.apply_delta(&ComputeInputDelta::RecipeVersionBumped {
            recipe_id: recipe.recipe_id.clone(),
            new_version: recipe.version,
        })?
    } else {
        Vec::new()
    };

    Ok(RecipeRef {
        digest: recipe.digest(),
        recipe_id: recipe.recipe_id,
        version: recipe.version,
        dirtied_dependents,
    })
}

/// Load a specific or latest version of a `CalcRecipe` from `krec`.
pub fn load_recipe(
    store: &ComputeStore<'_>,
    recipe_id: &str,
    version: Option<u64>,
) -> Result<Option<CalcRecipe>, ComputeError> {
    let key_part = match version {
        Some(v) => format!("{v:020}"),
        None => "latest".to_owned(),
    };
    let Some(raw) = store.get_raw("krec", &[recipe_id, &key_part])? else {
        return Ok(None);
    };
    let r: CalcRecipe = serde_json::from_slice(&raw)
        .map_err(|e| ComputeError::InvalidInput(format!("decode krec: {e}")))?;
    Ok(Some(r))
}

pub fn load_latest_recipe(
    store: &ComputeStore<'_>,
    recipe_id: &str,
) -> Result<Option<CalcRecipe>, ComputeError> {
    load_recipe(store, recipe_id, None)
}

/// Bind concrete entity/period series into executable `CalcRequest`s according to `recipe`,
/// validating slot schemas and `applicability_bounds`.
pub fn bind_recipe_requests(
    recipe: &CalcRecipe,
    bindings: &BTreeMap<String, AlignedInputSeries>,
    calc_prefix: &str,
) -> Result<Vec<CalcRequest>, ComputeError> {
    for slot in &recipe.input_schema {
        let series = bindings.get(&slot.slot_name).ok_or_else(|| {
            ComputeError::IncompleteSeries(format!(
                "recipe '{}' missing bound slot '{}'",
                recipe.recipe_id, slot.slot_name
            ))
        })?;
        let got_metric = normalize_field_key(&series.metric_key);
        let exp_metric = normalize_field_key(&slot.metric_key);
        if got_metric != exp_metric {
            return Err(ComputeError::InvalidInput(format!(
                "slot '{}' expected metric '{}', got '{}'",
                slot.slot_name, exp_metric, got_metric
            )));
        }
        if series.unit.additive_scale_to(&slot.expected_unit).is_none() {
            return Err(ComputeError::IncompatibleUnit {
                left: slot.expected_unit.clone(),
                right: series.unit.clone(),
            });
        }
        if let Some(req_flow) = slot.required_flow
            && series.points.iter().any(|p| p.flow != req_flow)
        {
            return Err(ComputeError::InvalidInput(format!(
                "slot '{}' requires flow {:?}",
                slot.slot_name, req_flow
            )));
        }
        if let Some((lo, hi)) = recipe.applicability_bounds.get(&slot.slot_name) {
            for (idx, pt) in series.points.iter().enumerate() {
                if let Some(v) = pt.value
                    && (v < *lo || v > *hi)
                {
                    return Err(ComputeError::InvalidInput(format!(
                        "slot '{}' value {v} at index {idx} outside applicability [{lo}, {hi}]",
                        slot.slot_name
                    )));
                }
            }
        }
    }

    let mut reqs = Vec::with_capacity(recipe.dag_template.len());
    for step in &recipe.dag_template {
        let mut step_inputs = Vec::with_capacity(step.input_slots.len());
        for slot_name in &step.input_slots {
            let s = bindings.get(slot_name).ok_or_else(|| {
                ComputeError::IncompleteSeries(format!(
                    "recipe '{}' step '{}' references unknown slot '{slot_name}'",
                    recipe.recipe_id, step.step_id
                ))
            })?;
            step_inputs.push(s.clone());
        }
        reqs.push(CalcRequest {
            calc_id: format!("{calc_prefix}::{}", step.step_id),
            formula_id: format!("{}@v{}", recipe.recipe_id, recipe.version),
            op: step.op.clone(),
            inputs: step_inputs,
            weights: step.weights.clone(),
            matrix_lhs: None,
            matrix_rhs: None,
            precision: recipe.default_precision,
            missing_policy: step.missing_policy.unwrap_or(MissingPolicy::Reject),
            correlation: 0.0,
            skip_align_check: false,
        });
    }
    Ok(reqs)
}

/// Register a recipe's steps as tracked nodes inside `ComputeDag` so future version bumps
/// automatically dirty them.
pub fn attach_recipe_to_dag(
    recipe: &CalcRecipe,
    bindings: &BTreeMap<String, AlignedInputSeries>,
    node_prefix: &str,
    dag: &mut ComputeDag,
) -> Result<Vec<String>, ComputeError> {
    let mut created_nodes = Vec::with_capacity(recipe.dag_template.len());
    let mut step_to_node: BTreeMap<String, String> = BTreeMap::new();

    for (s_name, series) in bindings {
        let mut reg = series.clone();
        if reg.series_id.is_empty() {
            reg.series_id = s_name.clone();
        }
        dag.register_input(reg);
    }

    for step in &recipe.dag_template {
        let nid = format!("{node_prefix}::{}", step.step_id);
        let mut input_ids = Vec::with_capacity(step.input_slots.len());
        for slot_ref in &step.input_slots {
            if let Some(prev_node) = step_to_node.get(slot_ref) {
                input_ids.push(prev_node.clone());
            } else if let Some(bound) = bindings.get(slot_ref) {
                let sid = if bound.series_id.is_empty() {
                    slot_ref.clone()
                } else {
                    bound.series_id.clone()
                };
                input_ids.push(sid);
            } else {
                return Err(ComputeError::IncompleteSeries(format!(
                    "recipe '{}' step '{}' missing slot '{slot_ref}'",
                    recipe.recipe_id, step.step_id
                )));
            }
        }
        let mut node = DagNode::new(
            nid.clone(),
            step.op.clone(),
            input_ids,
            step.output_unit.clone(),
        );
        node.recipe_id = Some(recipe.recipe_id.clone());
        node.recipe_version = Some(recipe.version);
        node.precision = recipe.default_precision;
        node.weights = step.weights.clone();
        node.missing_policy = step.missing_policy.unwrap_or(MissingPolicy::Reject);
        dag.add_node(node)?;
        step_to_node.insert(step.step_id.clone(), nid.clone());
        created_nodes.push(nid);
    }
    Ok(created_nodes)
}
