//! Live observations with optional operator-supplied cycle evidence.
pub(super) mod evidence;
use super::contracts::{Access, Client, Tool, ToolError};
use ToolError::InvalidArguments as Invalid;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(super) const TOOLS: &[Tool] = &[
    Tool {
        name: "get_project_health",
        description: "Read one project's observed ticket, execution and usage totals by UUID or exact key. Null means incomplete.",
        access: Access::Read,
        schema: || json!({"type":"object","properties":{"project_id":{"type":"string","minLength":1,"maxLength":64,"description":"Project UUID or exact key"}},"required":["project_id"],"additionalProperties":false}),
        call: |c, a| report(c, a, false),
    },
    Tool {
        name: "get_equilibrium_report",
        description: "Check up to five project keys or UUIDs. Returns incomplete when evidence is unavailable. Historical failures are not active blockers.",
        access: Access::Read,
        schema: || json!({"type":"object","properties":{"projects":{"type":"array","items":{"type":"string","minLength":1,"maxLength":64},"minItems":1,"maxItems":5,"uniqueItems":true}},"required":["projects"],"additionalProperties":false}),
        call: |c, a| report(c, a, true),
    },
];

fn uuid(v: &Value) -> Option<Uuid> {
    Uuid::parse_str(v.as_str()?).ok().filter(|u| !u.is_nil())
}

fn read(c: &dyn Client, path: &str) -> Option<Value> {
    let data = c.get(path).ok()?.body;
    (data.to_string().len() <= 1024 * 1024).then_some(data)
}

// Require stable totals and unique row identities. Truncation never becomes a zero.
fn pages(c: &dyn Client, path: &str) -> Option<Vec<Value>> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut total = None;
    for page in 1..=10 {
        let body = read(c, &format!("{path}&page={page}&size=100"))?;
        let n = body["total"].as_u64()?;
        if n > 1000 || total.replace(n).is_some_and(|prev| prev != n) {
            return None;
        }
        let items = body["items"].as_array()?;
        if items.len() > 100
            || items
                .iter()
                .any(|r| uuid(&r["id"]).is_none_or(|id| !seen.insert(id)))
        {
            return None;
        }
        rows.extend(items.iter().cloned());
        if rows.len() as u64 == n {
            return Some(rows);
        }
        if items.is_empty() || rows.len() as u64 > n {
            return None;
        }
    }
    None
}

pub(super) fn resolve(c: &dyn Client, key: &str) -> Option<Uuid> {
    let mut matches = pages(c, &format!("/projects?q={key}"))?
        .into_iter()
        .filter(|p| p["key"] == key);
    let id = uuid(&matches.next()?["id"])?;
    matches.next().is_none().then_some(id)
}

fn tickets(c: &dyn Client, id: Uuid) -> Option<Value> {
    let rows = pages(c, &format!("/tickets?project_id={id}&include_total=true"))?;
    let (mut open, mut blocked, mut waiting, mut actionable, mut review, mut pr, mut active) =
        (0, 0, 0, 0, 0, 0, 0);
    for t in rows {
        if uuid(&t["project_id"])? != id {
            return None;
        }
        let dependency = t["waiting_on"].as_bool()?;
        match t["status"].as_str()? {
            "done" | "cancelled" => continue,
            "blocked" => blocked += 1,
            "todo" | "backlog" if !dependency => actionable += 1,
            "todo" | "backlog" => (),
            "needs_refinement" | "awaiting_review" | "ready_for_review" => review += 1,
            "pr_opened" => pr += 1,
            "in_progress" | "quality_gate_running" => active += 1,
            _ => return None,
        }
        open += 1;
        if dependency {
            waiting += 1
        }
    }
    Some(
        json!({"open":open,"actionable":actionable,"blocked":blocked,"waiting_on_dependencies":waiting,"review_or_refinement":review,"pr_opened_status":pr,"in_progress_or_testing":active}),
    )
}
fn runs(c: &dyn Client, id: Uuid, status: &str) -> Option<u64> {
    let body = read(
        c,
        &format!("/agent-runs?project_id={id}&status={status}&page=1&size=1"),
    )?;
    let n = body["total"].as_u64()?;
    let items = body["items"].as_array()?;
    (items.len() == usize::from(n > 0) && items.iter().all(|r| r["status"] == status)).then_some(n)
}
fn workers(c: &dyn Client) -> Option<Value> {
    let body = read(c, "/agent-workers")?;
    let rows = body["items"].as_array()?;
    let mut slots = 0u64;
    for r in rows {
        if r["status"].as_str()? == "online" {
            slots = slots.checked_add(r["available_slots"].as_u64()?)?
        }
    }
    Some(json!({"visible_workers":rows.len(),"online_slots":slots}))
}
fn usage(c: &dyn Client, id: Uuid) -> Option<Value> {
    let u = read(c, &format!("/projects/{id}/usage"))?;
    if uuid(&u["project_id"])? != id {
        return None;
    }
    let cost = if u["cost_available"].as_bool()? {
        u["estimated_cost_micros"].as_u64()
    } else {
        None
    };
    Some(
        json!({"total_tokens":u["total_tokens"].as_u64()?,"estimated_cost_micros":cost,"cost_currency":u["cost_currency"].as_str().filter(|s|s.len()==3),"from":u["from"].as_str(),"to":u["to"].as_str()}),
    )
}
fn observe(c: &dyn Client, id: Uuid) -> Value {
    let mut data = json!({"project_id":id,"tickets":tickets(c,id),"queued":runs(c,id,"queued"),"running":runs(c,id,"running"),"failed_history":runs(c,id,"failed"),"usage":usage(c,id)});
    let mut unknown: Vec<_> = ["tickets", "queued", "running", "failed_history", "usage"]
        .into_iter()
        .filter(|k| data[*k].is_null())
        .collect();
    if data["usage"]["estimated_cost_micros"].is_null() || data["usage"]["cost_currency"].is_null()
    {
        unknown.push("cost")
    }
    data["unknown_indicators"] = json!(unknown);
    data
}
fn report(c: &dyn Client, args: &Value, multi: bool) -> Result<Value, ToolError> {
    if args.as_object().is_none_or(|o| o.len() != 1) {
        return Err(Invalid);
    }
    let requested = if multi {
        args["projects"].as_array().ok_or(Invalid)?.as_slice()
    } else {
        std::slice::from_ref(&args["project_id"])
    };
    let mut keys = HashSet::new();
    if !(1..=5).contains(&requested.len()) {
        return Err(Invalid);
    }
    for p in requested {
        let key = p.as_str().ok_or(Invalid)?;
        if !keys.insert(key)
            || (uuid(p).is_none()
                && !(key.len() <= 64
                    && key.starts_with(|c: char| c.is_ascii_uppercase())
                    && key.bytes().all(|b| {
                        b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                    })))
        {
            return Err(Invalid);
        }
    }
    let mut ids = HashSet::new();
    let mut projects = vec![];
    for p in requested {
        let Some(id) = uuid(p).or_else(|| resolve(c, p.as_str()?)) else {
            if !multi {
                return Err(ToolError::Unavailable);
            }
            projects.push(json!({"requested":p,"unknown_indicators":["project"]}));
            continue;
        };
        if !ids.insert(id) {
            return Err(Invalid);
        }
        let mut project = observe(c, id);
        project["requested"] = p.clone();
        projects.push(project);
    }
    let blocked = projects.iter().any(|p| {
        [&p["tickets"]["open"], &p["queued"], &p["running"]]
            .iter()
            .any(|v| v.as_u64().is_some_and(|n| n > 0))
    });
    let workers = workers(c);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs());
    let proof = if multi
        && ids.len() == projects.len()
        && projects
            .iter()
            .all(|p| !p["tickets"].is_null() && !p["usage"].is_null())
    {
        c.equilibrium_evidence()
            .and_then(|source| evidence::check(source, &ids, now?))
    } else {
        None
    };
    let mut unknown = if proof.is_none() {
        vec![
            "open_pull_requests",
            "failed_quality_gates",
            "pending_human_decisions",
            "production_alignment",
            "two_clean_cycles",
            "evidence_freshness",
        ]
    } else {
        vec![]
    };
    if workers.is_none() {
        unknown.push("workers");
    }
    let work = blocked || proof.as_ref().is_some_and(|e| e.current_blocker);
    let complete = unknown.is_empty()
        && projects
            .iter()
            .all(|p| p["unknown_indicators"] == json!([]));
    let certified = !work && complete && proof.as_ref().is_some_and(|e| e.clean);
    let assessment = if certified {
        "equilibrium"
    } else if work {
        "work_remaining"
    } else {
        "incomplete"
    };
    Ok(json!({
        "observed_at_unix":now,"projects":projects,"workspace":workers,
        "assessment":assessment,"equilibrium":certified,"evidence_complete":complete,
        "cycle_evidence":proof.map(|e|e.summary),"unknown_indicators":unknown,
        "sources":["/tickets","/agent-runs","/projects/{id}/usage","/agent-workers"]
    }))
}

#[cfg(test)]
mod tests;
