use serde_json::{json, Map, Value};

pub const PROJECT_PATTERN: &str = "^[a-z0-9][a-z0-9-]{0,62}$";
pub const BRANCH_PATTERN: &str = "^feat/[a-zA-Z0-9._/-]+$";
const LOCAL_HEAD_PATTERN: &str = "^[0-9a-f]{40}$";
pub const CLAIM_KEY_PATTERN: &str = "^[A-Za-z0-9._:-]{8,200}$";

pub const TOOL_NAMES: [&str; 39] = [
    "register_project",
    "list_projects",
    "update_project",
    "create_ticket",
    "get_tickets",
    "update_ticket",
    "update_ticket_status",
    "read_chat",
    "post_chat",
    "open_pr",
    "list_prs",
    "get_pr_diff",
    "wait_for_ci",
    "review_pr",
    "log_private_note",
    "claim_ticket",
    "renew_lease",
    "release_lease",
    "list_agent_runs",
    "request_approval",
    "list_approvals",
    "decide_approval",
    "request_validation",
    "claim_validation",
    "record_validation",
    "list_validations",
    "register_artifact",
    "list_artifacts",
    "read_artifact",
    "record_decision",
    "list_decisions",
    "select_model",
    "request_review",
    "claim_review",
    "release_review",
    "list_review_tasks",
    "enqueue_merge",
    "list_merge_queue",
    "process_merge_queue",
];

/// Ferramentas extras de leitura do repo, expostas apenas para o papel `pm`
/// (read-only, restritas ao repo_path do proprio projeto).
pub const PM_TOOL_NAMES: [&str; 3] = ["list_files", "read_file", "search_code"];

pub fn tool_description(name: &str) -> &'static str {
    match name {
        "register_project" => "Registra um projeto multi-tenant no workspace global (admin).",
        "list_projects" => {
            "Lista projetos visiveis para o token (admin: todos; worker: o proprio)."
        }
        "update_project" => "Atualiza configuracao do projeto (admin): ready mode, aprovacao humana, CI, repo GitHub.",
        "create_ticket" => "Cria ticket estruturado; status ready exige modo auto (PM) ou admin.",
        "get_tickets" => "Lista tickets do projeto com filtro opcional.",
        "update_ticket" => "Edita conteudo de ticket ainda nao iniciado (backlog/ready/blocked; admin ou PM).",
        "update_ticket_status" => {
            "Aplica transicao de estado validada; backlog->ready exige admin ou PM em modo auto."
        }
        "read_chat" => "Le mensagens do canal do projeto desde since_id.",
        "post_chat" => "Publica mensagem no canal do projeto.",
        "open_pr" => "Abre PR interna ligada a ticket e dispara CI pendente.",
        "list_prs" => "Lista PRs do projeto filtradas por status.",
        "get_pr_diff" => "Retorna diff da PR contra main.",
        "wait_for_ci" => "Retorna status/logs da CI do head_sha atual.",
        "review_pr" => "Registra approve/request_changes; autor nao revisa o proprio PR.",
        "log_private_note" => "Registra nota privada write-only para auditoria do operador.",
        "claim_ticket" => "Worker reivindica ticket elegivel atomicamente e cria lease + run duravel.",
        "renew_lease" => "Worker renova o lease do ticket que possui.",
        "release_lease" => "Worker encerra lease/run (completed/failed); falha devolve ticket para ready.",
        "list_agent_runs" => "Lista runs duraveis do projeto (admin), com filtro opcional por ticket/status.",
        "request_approval" => "Enfileira pedido de aprovacao humana para o head_sha atual de uma PR (admin).",
        "list_approvals" => "Lista a fila de aprovacoes do projeto (filtros status/pr_id).",
        "decide_approval" => "Operador aprova/rejeita em lote pedidos pendentes; validade e por head_sha.",
        "request_validation" => "Cria validacao pendente para o head_sha atual de uma PR (admin).",
        "claim_validation" => "Reivindica atomicamente a proxima validacao pendente (ou retoma a propria em running) e devolve checkout/config (admin/validator).",
        "record_validation" => "Registra andamento/resultado de validacao e fases (admin/validator).",
        "list_validations" => "Lista validacoes do projeto (filtros pr_id/status).",
        "register_artifact" => "Registra artefato (log, print, relatorio) ligado a ticket/PR/validacao.",
        "list_artifacts" => "Lista artefatos do projeto com filtros ticket/pr/validation/kind.",
        "read_artifact" => "Le o conteudo de um artefato registrado (texto ou base64) dentro do diretorio de artefatos configurado.",
        "record_decision" => "Registra decisao determinista de modelo/effort (admin).",
        "list_decisions" => "Lista decisoes de modelo registradas no projeto.",
        "select_model" => "Executa o rule engine deterministico (alias/effort) e registra a decisao (admin/operador ou papel para o proprio papel).",
        "request_review" => "Enfileira tarefa de revisao para o head_sha atual de uma PR aberta (admin); idempotente enquanto pendente.",
        "claim_review" => "Reviewer reivindica atomicamente a proxima tarefa de revisao (ou retoma a propria) com decisao de modelo registrada e contexto completo.",
        "release_review" => "Reviewer devolve a tarefa reivindicada para a fila (pending) ou a encerra como failed (reviewer/admin).",
        "list_review_tasks" => "Lista tarefas da fila de revisao do projeto com filtros pr_id/status.",
        "enqueue_merge" => "Enfileira PR aprovada para a merge queue sequencial somente se o merge gate atual passar (admin).",
        "list_merge_queue" => "Lista a merge queue do projeto com filtros status/pr_id.",
        "process_merge_queue" => "Processa a merge queue sequencialmente revalidando gate/head/head_sha de cada entrada (admin).",
        "list_files" => "PM (read-only): lista arquivos do repo do projeto.",
        "read_file" => "PM (read-only): le um arquivo do repo do projeto.",
        "search_code" => "PM (read-only): busca texto no repo do projeto.",
        _ => "",
    }
}

fn model_override_schema() -> Value {
    json!({
        "type": "object",
        "required": ["alias"],
        "additionalProperties": false,
        "properties": {
            "alias": {"type": "string", "minLength": 1, "maxLength": 64},
            "effort": {"type": "string", "minLength": 1, "maxLength": 32},
            "ignore_budget": {
                "type": "boolean",
                "description": "Evita apenas o downgrade do rule engine para o alias budget; o model-proxy continua autoritativo e bloqueia aliases diferentes do alias budget com HTTP 402 budget_exhausted enquanto o budget estiver esgotado."
            }
        }
    })
}

/// Politica de override manual de modelo (por papel); o engine deterministico
/// aplica esse override antes das regras de budget/disponibilidade. O
/// ignore_budget controla somente a selecao local (evita o downgrade do rule
/// engine); o bloqueio efetivo de gastos e sempre aplicado pelo model-proxy.
pub fn model_policy_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "overrides": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": model_override_schema(),
                    "reviewer": model_override_schema(),
                    "validator": model_override_schema(),
                    "pm": model_override_schema()
                }
            }
        }
    })
}

fn validation_phase_schema() -> Value {
    json!({
        "type": "object",
        "required": ["name", "kind", "cmd"],
        "additionalProperties": false,
        "properties": {
            "name": {"type": "string", "minLength": 1, "maxLength": 128},
            "kind": {"enum": ["build", "lua", "server", "visual", "smoke"]},
            "cmd": {
                "oneOf": [
                    {"type": "string", "minLength": 1, "maxLength": 8192},
                    {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 64,
                        "items": {"type": "string", "maxLength": 2048}
                    }
                ]
            },
            "cwd": {"type": "string", "minLength": 1, "maxLength": 512},
            "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 7200},
            "env": {
                "type": "object",
                "maxProperties": 32,
                "additionalProperties": {"type": "string", "maxLength": 4096}
            },
            "screenshots": {"type": "boolean"}
        }
    })
}

/// Configuracao deterministica do validator por projeto; as fases sao
/// executadas na ordem declarada (build/lua/server/visual/smoke).
pub fn validation_config_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "required": {"type": "boolean"},
            "phases": {
                "type": "array",
                "maxItems": 20,
                "items": validation_phase_schema()
            }
        }
    })
}

/// JSON schema estrito (additionalProperties: false) de cada tool MCP.
pub fn schema_for(name: &str) -> Option<Value> {
    let schema = match name {
        "register_project" => json!({
            "type": "object",
            "required": ["project_id", "repo_path", "ci_config", "smoke_test_cmd", "required_approvals"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "repo_path": {"type": "string", "minLength": 1, "maxLength": 4096},
                "ci_config": {"type": "object"},
                "smoke_test_cmd": {"type": "string", "maxLength": 4096},
                "required_approvals": {"type": "integer", "minimum": 1, "maximum": 5},
                "ticket_ready_mode": {"enum": ["auto", "manual"]},
                "human_approval_required": {"type": "boolean"},
                "github_repo": {"type": "string", "maxLength": 200},
                "model_policy": model_policy_schema(),
                "validation_config": validation_config_schema(),
                "auto_merge": {"type": "boolean"}
            }
        }),
        "list_projects" => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }),
        "update_project" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ci_config": {"type": "object"},
                "smoke_test_cmd": {"type": "string", "maxLength": 4096},
                "required_approvals": {"type": "integer", "minimum": 1, "maximum": 5},
                "ticket_ready_mode": {"enum": ["auto", "manual"]},
                "human_approval_required": {"type": "boolean"},
                "github_repo": {"type": "string", "maxLength": 200},
                "model_policy": model_policy_schema(),
                "validation_config": validation_config_schema(),
                "auto_merge": {"type": "boolean"}
            }
        }),
        "create_ticket" => json!({
            "type": "object",
            "required": ["project_id", "payload"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                },
                "payload": {
                    "type": "object",
                    "required": ["type", "title", "description", "acceptance_criteria", "depends_on"],
                    "additionalProperties": false,
                    "properties": {
                        "type": {"enum": ["feature", "refactor", "bugfix", "removal", "hardening"]},
                        "title": {"type": "string", "minLength": 1, "maxLength": 300},
                        "description": {"type": "string", "maxLength": 20000},
                        "target_files": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "contracts": {"type": "object"},
                        "acceptance_criteria": {
                            "type": "array",
                            "minItems": 1,
                            "items": {"type": "string"},
                            "maxItems": 100
                        },
                        "depends_on": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "status": {"enum": ["backlog", "ready"]},
                        "difficulty": {"enum": ["easy", "normal", "hard"]},
                        "priority": {"enum": ["low", "medium", "high", "urgent"]}
                    }
                }
            }
        }),
        "get_tickets" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "filter": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "status": {"type": "string"},
                        "assignee": {"type": "string"},
                        "id": {"type": "string"}
                    }
                }
            }
        }),
        "update_ticket" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "changes"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                },
                "changes": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "type": {"enum": ["feature", "refactor", "bugfix", "removal", "hardening"]},
                        "title": {"type": "string", "minLength": 1, "maxLength": 300},
                        "description": {"type": "string", "maxLength": 20000},
                        "target_files": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "contracts": {"type": "object"},
                        "acceptance_criteria": {
                            "type": "array",
                            "minItems": 1,
                            "items": {"type": "string"},
                            "maxItems": 100
                        },
                        "depends_on": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "difficulty": {"enum": ["easy", "normal", "hard"]},
                        "priority": {"enum": ["low", "medium", "high", "urgent"]}
                    }
                }
            }
        }),
        "update_ticket_status" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "status"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "status": {"enum": ["backlog", "ready", "in_progress", "in_review", "changes_requested", "blocked", "done"]},
                "reason": {"type": "string", "maxLength": 4000},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                }
            }
        }),
        "read_chat" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "since_id": {"type": "integer", "minimum": 0}
            }
        }),
        "post_chat" => json!({
            "type": "object",
            "required": ["project_id", "sender", "message"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "sender": {"type": "string", "maxLength": 128},
                "message": {"type": "string", "minLength": 1, "maxLength": 20000},
                "expected_run_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                }
            }
        }),
        "open_pr" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "branch", "title", "description"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "branch": {"type": "string", "pattern": BRANCH_PATTERN},
                "expected_local_head": {"type": "string", "pattern": LOCAL_HEAD_PATTERN},
                "bolt_checkpoint": {"type":"boolean"},
                "expected_attempt": {"type":"integer","minimum":1},
                "title": {"type": "string", "maxLength": 300},
                "description": {"type": "string", "maxLength": 20000}
            }
        }),
        "list_prs" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "status": {"enum": ["open", "merged", "closed"]}
            }
        }),
        "get_pr_diff" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"}
            }
        }),
        "wait_for_ci" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"}
            }
        }),
        "review_pr" => json!({
            "type": "object",
            "required": ["project_id", "pr_id", "reviewer_id", "decision", "comments"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"},
                "reviewer_id": {"type": "string"},
                "decision": {"enum": ["approve", "request_changes"]},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "comments": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["file", "line", "issue"],
                        "additionalProperties": false,
                        "properties": {
                            "file": {"type": "string"},
                            "line": {"type": "integer", "minimum": 1},
                            "issue": {"type": "string", "minLength": 1}
                        }
                    },
                    "maxItems": 500
                }
            }
        }),
        "log_private_note" => json!({
            "type": "object",
            "required": ["project_id", "agent_id", "turn_phase", "note"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "agent_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "turn_phase": {"type": "string", "minLength": 1, "maxLength": 128},
                "note": {"type": "string", "minLength": 2, "maxLength": 4000}
            }
        }),
        "list_files" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "path": {"type": "string", "maxLength": 4096},
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000}
            }
        }),
        "read_file" => json!({
            "type": "object",
            "required": ["project_id", "path"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "path": {"type": "string", "minLength": 1, "maxLength": 4096}
            }
        }),
        "search_code" => json!({
            "type": "object",
            "required": ["project_id", "query"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "query": {"type": "string", "minLength": 1, "maxLength": 300},
                "path": {"type": "string", "maxLength": 4096},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500}
            }
        }),
        "claim_ticket" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600},
                "durable_task_id": {"type": "string", "minLength": 1, "maxLength": 200},
                "claim_key": {"type": "string", "minLength": 8, "maxLength": 200, "pattern": CLAIM_KEY_PATTERN}
            }
        }),
        "renew_lease" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600},
                "expected_attempt": {"type":"integer","minimum":1},
                "begin_bolt": {"type":"boolean"}
            }
        }),
        "release_lease" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "final_status": {"enum": ["completed", "failed"]},
                "expected_attempt": {"type":"integer","minimum":1},
                "note": {"type": "string", "maxLength": 4000}
            }
        }),
        "list_agent_runs" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "status": {"enum": ["running", "completed", "failed", "abandoned"]}
            }
        }),
        "request_approval" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1}
            }
        }),
        "list_approvals" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "status": {"enum": ["pending", "approved", "rejected", "stale"]},
                "pr_id": {"type": "string"}
            }
        }),
        "decide_approval" => json!({
            "type": "object",
            "required": ["project_id", "approval_ids", "decision"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "approval_ids": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 100,
                    "items": {"type": "string", "minLength": 1, "maxLength": 64}
                },
                "decision": {"enum": ["approve", "reject"]},
                "note": {"type": "string", "maxLength": 4000}
            }
        }),
        "request_validation" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1}
            }
        }),
        "claim_validation" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "validation_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "record_validation" => json!({
            "type": "object",
            "required": ["project_id", "validation_id", "status"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "validation_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "status": {"enum": ["pending", "running", "pass", "fail"]},
                "phases": {
                    "type": "array",
                    "maxItems": 50,
                    "items": {
                        "type": "object",
                        "required": ["name", "status"],
                        "additionalProperties": false,
                        "properties": {
                            "name": {"type": "string", "minLength": 1, "maxLength": 128},
                            "status": {"enum": ["pending", "running", "pass", "fail", "skip"]},
                            "summary": {"type": "string", "maxLength": 4000},
                            "artifacts": {
                                "type": "array",
                                "maxItems": 100,
                                "items": {"type": "string", "maxLength": 200}
                            }
                        }
                    }
                },
                "summary": {"type": "string", "maxLength": 8000}
            }
        }),
        "list_validations" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"},
                "status": {"enum": ["pending", "running", "pass", "fail"]}
            }
        }),
        "register_artifact" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "kind", "path"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "pr_id": {"type": "string", "maxLength": 64},
                "validation_id": {"type": "string", "maxLength": 64},
                "kind": {"type": "string", "minLength": 1, "maxLength": 64},
                "path": {"type": "string", "minLength": 1, "maxLength": 4096},
                "mime": {"type": "string", "maxLength": 128},
                "metadata": {"type": "object"}
            }
        }),
        "list_artifacts" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "pr_id": {"type": "string"},
                "validation_id": {"type": "string"},
                "kind": {"type": "string"}
            }
        }),
        "read_artifact" => json!({
            "type": "object",
            "required": ["project_id", "artifact_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "artifact_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "record_decision" => json!({
            "type": "object",
            "required": ["project_id", "role", "stage", "model_alias", "effort", "rule_applied"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "maxLength": 64},
                "agent_id": {"type": "string", "maxLength": 128},
                "role": {"type": "string", "minLength": 1, "maxLength": 64},
                "stage": {"type": "string", "minLength": 1, "maxLength": 64},
                "model_alias": {"type": "string", "minLength": 1, "maxLength": 128},
                "effort": {"type": "string", "minLength": 1, "maxLength": 32},
                "rule_applied": {"type": "string", "minLength": 1, "maxLength": 256},
                "context_policy": {"type": "string", "maxLength": 64},
                "fallback_alias": {"type": "string", "maxLength": 128},
                "details": {"type": "object"}
            }
        }),
        "list_decisions" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "role": {"type": "string"},
                "stage": {"type": "string"}
            }
        }),
        "select_model" => json!({
            "type": "object",
            "required": ["project_id", "role"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "role": {"enum": ["worker", "reviewer", "validator", "pm"]},
                "stage": {"type": "string", "maxLength": 64},
                "ticket_id": {"type": "string", "maxLength": 64},
                "pr_id": {"type": "string", "maxLength": 64},
                "difficulty": {"enum": ["easy", "normal", "hard"]},
                "attempts": {"type": "integer", "minimum": 0, "maximum": 1000},
                "failures": {"type": "integer", "minimum": 0, "maximum": 1000},
                "diff_lines": {"type": "integer", "minimum": 0, "maximum": 100000000},
                "diff_files": {"type": "integer", "minimum": 0, "maximum": 1000000},
                "areas": {
                    "type": "array",
                    "maxItems": 50,
                    "items": {"type": "string", "minLength": 1, "maxLength": 64}
                },
                "visual_validation": {"type": "boolean"},
                "manual_override": {"type": "string", "minLength": 1, "maxLength": 160}
            }
        }),
        "request_review" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "claim_review" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600}
            }
        }),
        "release_review" => json!({
            "type": "object",
            "required": ["project_id", "review_task_id", "status"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "status": {"enum": ["pending", "failed"]},
                "reason": {"type": "string", "maxLength": 2000}
            }
        }),
        "list_review_tasks" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "maxLength": 64},
                "status": {"enum": ["pending", "claimed", "completed", "failed", "stale"]}
            }
        }),
        "enqueue_merge" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "list_merge_queue" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "maxLength": 64},
                "status": {"enum": ["queued", "processing", "merged", "blocked", "stale", "cancelled"]}
            }
        }),
        "process_merge_queue" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000}
            }
        }),
        _ => return None,
    };
    Some(schema)
}

#[derive(Debug, Clone)]
pub struct ValidationError(pub String);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ValidationError {}

fn pattern_matches(pattern: &str, value: &str) -> bool {
    match pattern {
        PROJECT_PATTERN => {
            let chars: Vec<char> = value.chars().collect();
            if chars.is_empty() || chars.len() > 63 {
                return false;
            }
            let first = chars[0];
            if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
                return false;
            }
            chars[1..]
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        }
        CLAIM_KEY_PATTERN => {
            let size = value.len();
            (8..=200).contains(&size)
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
        }
        LOCAL_HEAD_PATTERN => {
            value.len() == 40
                && value
                    .bytes()
                    .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        }
        BRANCH_PATTERN => {
            let Some(rest) = value.strip_prefix("feat/") else {
                return false;
            };
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
        }
        _ => false,
    }
}

fn type_ok(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => true,
    }
}

fn check_string_lengths(
    schema: &Map<String, Value>,
    value: &str,
    path: &str,
) -> Result<(), ValidationError> {
    let len = value.chars().count() as i64;
    if let Some(min) = schema.get("minLength").and_then(Value::as_i64) {
        if len < min {
            return Err(ValidationError(format!("{path}: minimo {min} caracteres")));
        }
    }
    if let Some(max) = schema.get("maxLength").and_then(Value::as_i64) {
        if len > max {
            return Err(ValidationError(format!("{path}: maximo {max} caracteres")));
        }
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        if !pattern_matches(pattern, value) {
            return Err(ValidationError(format!("{path}: formato invalido")));
        }
    }
    Ok(())
}

fn check_number_bounds(
    schema: &Map<String, Value>,
    value: &Value,
    path: &str,
) -> Result<(), ValidationError> {
    let Some(num) = value.as_f64() else {
        return Ok(());
    };
    if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
        if num < min {
            return Err(ValidationError(format!("{path}: minimo {min}")));
        }
    }
    if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
        if num > max {
            return Err(ValidationError(format!("{path}: maximo {max}")));
        }
    }
    Ok(())
}

pub fn validate(schema: &Value, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected_const) = schema_obj.get("const") {
        if value != expected_const {
            return Err(ValidationError(format!(
                "{path}: deve ser {expected_const}"
            )));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("enum") {
        if !options.iter().any(|opt| opt == value) {
            return Err(ValidationError(format!(
                "{path}: valor deve estar em {}",
                serde_json::to_string(options).unwrap_or_default()
            )));
        }
    }
    if let Some(expected) = schema_obj.get("type").and_then(Value::as_str) {
        if !type_ok(value, expected) {
            return Err(ValidationError(format!("{path}: esperado {expected}")));
        }
    }
    if let Some(text) = value.as_str() {
        check_string_lengths(schema_obj, text, path)?;
    }
    if value.is_number() {
        check_number_bounds(schema_obj, value, path)?;
    }
    if let Some(items) = value.as_array() {
        let len = items.len() as i64;
        if let Some(min) = schema_obj.get("minItems").and_then(Value::as_i64) {
            if len < min {
                return Err(ValidationError(format!("{path}: minimo {min} itens")));
            }
        }
        if let Some(max) = schema_obj.get("maxItems").and_then(Value::as_i64) {
            if len > max {
                return Err(ValidationError(format!("{path}: maximo {max} itens")));
            }
        }
        if let Some(item_schema) = schema_obj.get("items") {
            for (idx, item) in items.iter().enumerate() {
                validate(item_schema, item, &format!("{path}[{idx}]"))?;
            }
        }
    }
    if let Some(map) = value.as_object() {
        let props = schema_obj.get("properties").and_then(Value::as_object);
        if let Some(Value::Array(required)) = schema_obj.get("required") {
            for req in required {
                if let Some(key) = req.as_str() {
                    if !map.contains_key(key) {
                        return Err(ValidationError(format!(
                            "{path}: campo obrigatorio ausente: {key}"
                        )));
                    }
                }
            }
        }
        if schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            let allowed: Vec<&String> = props.map(|p| p.keys().collect()).unwrap_or_default();
            let mut extra: Vec<&String> = map
                .keys()
                .filter(|key| !allowed.iter().any(|a| *a == *key))
                .collect();
            extra.sort();
            if !extra.is_empty() {
                let names = extra
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ValidationError(format!(
                    "{path}: campos nao permitidos: {names}"
                )));
            }
        }
        if let Some(props) = props {
            for (key, sub) in props {
                if let Some(sub_value) = map.get(key) {
                    validate(sub, sub_value, &format!("{path}.{key}"))?;
                }
            }
        }
    }
    Ok(())
}

/// Valida os argumentos de uma tool pelo nome; devolve None se a tool nao existir.
pub fn validate_tool(name: &str, arguments: &Value) -> Result<bool, ValidationError> {
    match schema_for(name) {
        Some(schema) => {
            validate(&schema, arguments, "$")?;
            Ok(true)
        }
        None => Ok(false),
    }
}
