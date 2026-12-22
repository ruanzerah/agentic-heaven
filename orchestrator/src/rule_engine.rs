//! Deterministic rule engine for model/effort selection.
//!
//! The engine is pure (no I/O): it receives ticket/PR facts, the project
//! override policy, an explicit operator override, and an optional
//! model-proxy availability/budget snapshot, and returns alias + effort + rule
//! applied. The service is responsible for collecting the facts, querying the
//! model-proxy, and persisting the decision in `decisions`.

use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const DEFAULT_BUDGET_ALIAS: &str = "budget";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualOverride {
    pub alias: String,
    pub effort: Option<String>,
    pub source: String,
    pub ignore_budget: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Availability {
    /// Map alias -> available, read from the model-proxy `/admin/status`.
    pub aliases: BTreeMap<String, bool>,
    pub budget_exhausted: bool,
    pub budget_alias: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RuleInput {
    pub role: String,
    pub stage: String,
    pub difficulty: String,
    pub ticket_type: String,
    pub priority: String,
    pub attempts: u32,
    pub failures: u32,
    pub diff_lines: u64,
    pub diff_files: u64,
    pub areas: Vec<String>,
    pub visual_validation: bool,
    pub manual_override: Option<ManualOverride>,
    pub availability: Option<Availability>,
}

impl Default for RuleInput {
    fn default() -> Self {
        Self {
            role: "worker".to_string(),
            stage: String::new(),
            difficulty: "normal".to_string(),
            ticket_type: "feature".to_string(),
            priority: "medium".to_string(),
            attempts: 0,
            failures: 0,
            diff_lines: 0,
            diff_files: 0,
            areas: Vec::new(),
            visual_validation: false,
            manual_override: None,
            availability: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuleDecision {
    pub model_alias: String,
    pub effort: String,
    pub rule_applied: String,
    pub fallback_alias: String,
    pub context_policy: String,
    pub details: Value,
}

#[derive(Debug, Clone)]
pub struct RuleError {
    pub code: String,
    pub message: String,
    pub details: Value,
}

pub fn validate_alias(alias: &str) -> Result<(), String> {
    if alias.is_empty() || alias.len() > 64 {
        return Err("alias must be 1..64 characters".to_string());
    }
    let mut chars = alias.chars();
    let Some(first) = chars.next() else {
        return Err("empty alias".to_string());
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(format!("invalid alias: {alias}"));
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c)) {
        return Err(format!("invalid alias: {alias}"));
    }
    Ok(())
}

pub fn validate_effort(effort: &str) -> Result<(), String> {
    if effort.is_empty() || effort.len() > 32 {
        return Err("effort must be 1..32 characters".to_string());
    }
    if !effort
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
    {
        return Err(format!("invalid effort: {effort}"));
    }
    Ok(())
}

/// Accepts `alias` or `alias:effort` (e.g., `worker-deep:high`).
pub fn parse_manual_override(
    spec: &str,
    source: &str,
    ignore_budget: bool,
) -> Result<ManualOverride, RuleError> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err(RuleError {
            code: "validation_error".to_string(),
            message: "empty manual_override".to_string(),
            details: json!({}),
        });
    }
    let (alias, effort) = match raw.split_once(':') {
        Some((alias, effort)) => (alias.trim(), Some(effort.trim())),
        None => (raw, None),
    };
    validate_alias(alias).map_err(|e| RuleError {
        code: "validation_error".to_string(),
        message: format!("invalid manual_override: {e}"),
        details: json!({"manual_override": spec}),
    })?;
    if let Some(effort) = effort {
        validate_effort(effort).map_err(|e| RuleError {
            code: "validation_error".to_string(),
            message: format!("invalid manual_override: {e}"),
            details: json!({"manual_override": spec}),
        })?;
    }
    Ok(ManualOverride {
        alias: alias.to_string(),
        effort: effort.map(|v| v.to_string()),
        source: source.to_string(),
        ignore_budget,
    })
}

pub fn is_risky_area(area: &str) -> bool {
    matches!(
        area.trim().to_ascii_lowercase().as_str(),
        "server"
            | "protocol"
            | "network"
            | "database"
            | "db"
            | "auth"
            | "security"
            | "ci"
            | "client"
            | "render"
            | "world"
            | "map"
    )
}

fn canonical_effort(alias: &str, visual_validation: bool, fallback_effort: &str) -> String {
    match alias {
        "worker-fast" => "low".to_string(),
        "worker-standard" => "medium".to_string(),
        "worker-deep" | "reviewer" | "reviewer-deep" | "planner" => "high".to_string(),
        "validator" => {
            if visual_validation {
                "medium".to_string()
            } else {
                "low".to_string()
            }
        }
        "budget" => "low".to_string(),
        _ => fallback_effort.to_string(),
    }
}

fn fallback_chain(alias: &str, budget_alias: &str) -> Vec<String> {
    let budget = budget_alias.to_string();
    let raw: Vec<&str> = match alias {
        "worker-deep" => vec!["worker-standard", "worker-fast", &budget],
        "worker-standard" => vec!["worker-fast", "worker-deep", &budget],
        "worker-fast" => vec!["worker-standard", "budget"],
        "reviewer-deep" => vec!["reviewer", "budget"],
        "reviewer" => vec!["reviewer-deep", "budget"],
        "planner" => vec!["worker-deep", "budget"],
        "validator" => vec!["worker-fast", "budget"],
        "budget" => vec![],
        _ => vec!["budget"],
    };
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let resolved = if item == "budget" {
            budget.clone()
        } else {
            item.to_string()
        };
        if resolved != alias && !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

fn base_candidate(input: &RuleInput) -> (String, String, String, i64) {
    let role = input.role.trim().to_ascii_lowercase();
    match role.as_str() {
        "pm" | "planner" | "brainstormer" => {
            let rule = if input.failures > 0 || input.attempts > 1 {
                "planner_retry"
            } else {
                "planner_baseline"
            };
            (
                "planner".to_string(),
                "high".to_string(),
                rule.to_string(),
                0,
            )
        }
        "reviewer" => {
            let risky = input.areas.iter().any(|a| is_risky_area(a));
            let complex = input.diff_lines >= 600
                || input.diff_files >= 20
                || input.failures >= 1
                || input.attempts >= 2
                || input.visual_validation
                || risky;
            if complex {
                (
                    "reviewer-deep".to_string(),
                    "high".to_string(),
                    "reviewer_deep_complex".to_string(),
                    0,
                )
            } else {
                (
                    "reviewer".to_string(),
                    "high".to_string(),
                    "reviewer_baseline".to_string(),
                    0,
                )
            }
        }
        "validator" => {
            if input.visual_validation {
                (
                    "validator".to_string(),
                    "medium".to_string(),
                    "validator_visual".to_string(),
                    0,
                )
            } else {
                (
                    "validator".to_string(),
                    "low".to_string(),
                    "validator_baseline".to_string(),
                    0,
                )
            }
        }
        "worker" => {
            let mut score: i64 = match input.difficulty.as_str() {
                "easy" => 1,
                "hard" => 3,
                _ => 2,
            };
            if input.attempts > 1 {
                score += (input.attempts - 1).min(2) as i64;
            }
            if input.failures > 0 {
                score += input.failures.min(3) as i64;
            }
            score += if input.diff_lines > 1500 {
                3
            } else if input.diff_lines > 600 {
                2
            } else if input.diff_lines > 200 {
                1
            } else {
                0
            };
            score += if input.diff_files > 25 {
                2
            } else if input.diff_files > 8 {
                1
            } else {
                0
            };
            if input.areas.iter().any(|a| is_risky_area(a)) {
                score += 1;
            }
            if input.visual_validation {
                score += 1;
            }
            if input.failures >= 2 || input.attempts >= 3 {
                return (
                    "worker-deep".to_string(),
                    "high".to_string(),
                    "worker_retry_escalation".to_string(),
                    score,
                );
            }
            if score <= 2 {
                (
                    "worker-fast".to_string(),
                    "low".to_string(),
                    "worker_tier_fast".to_string(),
                    score,
                )
            } else if score <= 4 {
                (
                    "worker-standard".to_string(),
                    "medium".to_string(),
                    "worker_tier_standard".to_string(),
                    score,
                )
            } else {
                (
                    "worker-deep".to_string(),
                    "high".to_string(),
                    "worker_tier_deep".to_string(),
                    score,
                )
            }
        }
        _ => (
            "worker-standard".to_string(),
            "medium".to_string(),
            "unknown_role_default".to_string(),
            0,
        ),
    }
}

/// Runs the deterministic selection. The order of precedence is:
/// 1. base rule by role/ticket/PR/diff facts;
/// 2. manual override (operator or project policy);
/// 3. budget exhausted in the proxy -> downgrade alias + low effort;
/// 4. availability in the proxy -> fallback chain (fails closed if
///    no alias is available).
pub fn select(input: &RuleInput) -> Result<RuleDecision, RuleError> {
    let role = input.role.trim().to_ascii_lowercase();
    if role.is_empty() {
        return Err(RuleError {
            code: "validation_error".to_string(),
            message: "role is required".to_string(),
            details: json!({}),
        });
    }
    let (base_alias, base_effort, base_rule, score) = base_candidate(input);
    let mut alias = base_alias.clone();
    let mut effort = base_effort.clone();
    let mut rule = base_rule.clone();

    if let Some(ov) = &input.manual_override {
        validate_alias(&ov.alias).map_err(|e| RuleError {
            code: "validation_error".to_string(),
            message: format!("invalid manual_override: {e}"),
            details: json!({"manual_override": {"alias": ov.alias, "effort": ov.effort, "source": ov.source}}),
        })?;
        if let Some(effort_value) = &ov.effort {
            validate_effort(effort_value).map_err(|e| RuleError {
                code: "validation_error".to_string(),
                message: format!("invalid manual_override: {e}"),
                details: json!({"manual_override": {"alias": ov.alias, "effort": ov.effort, "source": ov.source}}),
            })?;
        }
        alias = ov.alias.clone();
        effort = ov
            .effort
            .clone()
            .unwrap_or_else(|| canonical_effort(&alias, input.visual_validation, &base_effort));
        rule = if ov.source == "project_policy" {
            "project_policy_override".to_string()
        } else {
            "manual_override".to_string()
        };
    }

    let budget_alias = input
        .availability
        .as_ref()
        .and_then(|a| a.budget_alias.clone())
        .unwrap_or_else(|| DEFAULT_BUDGET_ALIAS.to_string());
    let mut budget_downgraded = false;
    let mut budget_overridden = false;
    if let Some(avail) = &input.availability {
        if avail.budget_exhausted {
            let ignore_budget = input
                .manual_override
                .as_ref()
                .map(|ov| ov.ignore_budget)
                .unwrap_or(false);
            if ignore_budget {
                // Contract: ignore_budget only prevents the local rule engine
                // downgrade; the model-proxy remains authoritative and returns
                // HTTP 402 budget_exhausted for aliases != budget alias.
                budget_overridden = true;
            } else {
                let had_override = input.manual_override.is_some();
                alias = budget_alias.clone();
                effort = "low".to_string();
                rule = if had_override {
                    "budget_downgrade_after_override".to_string()
                } else {
                    "budget_downgrade".to_string()
                };
                budget_downgraded = true;
            }
        }
    }

    let mut availability_fallback_from: Option<String> = None;
    let mut availability_fallback_chain: Vec<String> = Vec::new();
    if let Some(avail) = &input.availability {
        let is_available = |name: &str| avail.aliases.get(name).copied().unwrap_or(false);
        if !is_available(&alias) {
            let chain = fallback_chain(&alias, &budget_alias);
            availability_fallback_chain = chain.clone();
            let original = alias.clone();
            let Some(chosen) = chain.into_iter().find(|candidate| is_available(candidate)) else {
                let mut unavailable: Vec<String> = avail
                    .aliases
                    .iter()
                    .filter(|(_, ok)| !**ok)
                    .map(|(name, _)| name.clone())
                    .collect();
                unavailable.sort();
                if !unavailable.contains(&original) {
                    unavailable.push(original.clone());
                    unavailable.sort();
                }
                return Err(RuleError {
                    code: "model_unavailable".to_string(),
                    message: format!(
                        "no model alias available in the model-proxy to replace {original} (unavailable: {})",
                        unavailable.join(", ")
                    ),
                    details: json!({
                        "requested_alias": original,
                        "unavailable_aliases": unavailable,
                        "budget_alias": budget_alias,
                        "budget_exhausted": avail.budget_exhausted,
                    }),
                });
            };
            availability_fallback_from = Some(original);
            alias = chosen;
            effort = canonical_effort(&alias, input.visual_validation, &effort);
            rule = format!("{rule}_availability_fallback");
        }
    }

    let chain = fallback_chain(&alias, &budget_alias);
    let fallback_alias = chain.first().cloned().unwrap_or_default();
    let stage = if input.stage.trim().is_empty() {
        match role.as_str() {
            "worker" => "implement",
            "reviewer" => "review",
            "validator" => "validate",
            "pm" | "planner" | "brainstormer" => "plan",
            _ => "default",
        }
    } else {
        input.stage.trim()
    };

    let details = json!({
        "engine": "deterministic-v1",
        "inputs": {
            "role": role,
            "stage": stage,
            "difficulty": input.difficulty,
            "ticket_type": input.ticket_type,
            "priority": input.priority,
            "attempts": input.attempts,
            "failures": input.failures,
            "diff_lines": input.diff_lines,
            "diff_files": input.diff_files,
            "areas": input.areas,
            "visual_validation": input.visual_validation,
            "score": score,
        },
        "base": {"alias": base_alias, "effort": base_effort, "rule": base_rule},
        "manual_override": input.manual_override.as_ref().map(|ov| json!({
            "alias": ov.alias,
            "effort": ov.effort,
            "source": ov.source,
            "ignore_budget": ov.ignore_budget,
        })),
        "budget": {
            "downgraded": budget_downgraded,
            "override_ignored_budget": budget_overridden,
            "alias": budget_alias,
            "exhausted": input.availability.as_ref().map(|a| a.budget_exhausted).unwrap_or(false),
        },
        "availability": {
            "checked": input.availability.is_some(),
            "fallback_from": availability_fallback_from,
            "fallback_chain": availability_fallback_chain,
        },
        "fallback_chain": chain,
    });

    Ok(RuleDecision {
        model_alias: alias,
        effort,
        rule_applied: rule,
        fallback_alias,
        context_policy: "clean".to_string(),
        details,
    })
}
