//! Work: users, projects, their tasks, and the time logged against them.

use eyre::Result;
use reqwest::Method;
use serde_json::{Map, Value};

use super::super::client::{FreeAgentClient, Payload};
use super::spec::{
    answer, create, delete, get, handler, item_id, list, object, update, Param, Resource, ToolSpec,
};

const USER: Resource = Resource::new("users", "user");
const PROJECT: Resource = Resource::new("projects", "project");
const TASK: Resource = Resource::new("tasks", "task");
const TIMESLIP: Resource = Resource::new("timeslips", "timeslip");

async fn timer(c: &FreeAgentClient, method: Method, input: &Value) -> Result<Value> {
    let path = format!("{}/timer", TIMESLIP.item_path(&item_id(input, "id")?));
    let answered = c.send(method, &path, &[], Payload::None).await?;
    Ok(answer(answered, &TIMESLIP.source(), || path))
}

fn timer_tool(name: &'static str, description: &'static str, method: Method) -> ToolSpec {
    ToolSpec::write(
        name,
        description,
        object(
            Map::from_iter([("id".to_string(), TIMESLIP.id_prop())]),
            &["id"],
        ),
        handler(move |c, input| {
            let method = method.clone();
            async move { timer(&c, method, &input).await }
        }),
    )
}

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        list(
            "freeagent.users_list",
            "List the people in the FreeAgent account, with their `url`s.",
            USER,
            vec![Param::view(&["all", "staff", "active_staff", "advisors", "active_advisors"])],
        ),
        get(
            "freeagent.user_get",
            "Get one user; id `me` is the connected user.",
            USER,
            vec![],
        ),
        list(
            "freeagent.projects_list",
            "List projects, paged.",
            PROJECT,
            vec![
                Param::view(&["active", "completed", "cancelled", "hidden"]),
                Param::sort(&["name", "contact_name", "contact_display_name", "created_at", "updated_at"]),
                Param::url("contact", "Only this contact's"),
                Param::flag("nested", "Include each project's contact in full"),
            ],
        ),
        get("freeagent.project_get", "Get one project.", PROJECT, vec![]),
        create(
            "freeagent.project_create",
            "Create a project.",
            PROJECT,
            "required: contact (url), name, status (Active, Completed, Cancelled, Hidden), \
             currency, budget_units (Hours, Days, Monetary); optional: budget, normal_billing_rate, \
             billing_period (hour, day), hours_per_day, contract_po_reference, starts_on, ends_on, \
             is_ir35, uses_project_invoice_sequence, include_unbilled_time_in_profitability",
            vec![],
        ),
        update(
            "freeagent.project_update",
            "Change a project (only the fields given change).",
            PROJECT,
            "the fields to change, as on freeagent.project_create",
        ),
        delete("freeagent.project_delete", "Delete a project.", PROJECT),
        list(
            "freeagent.tasks_list",
            "List tasks, paged.",
            TASK,
            vec![
                Param::url("project", "Only this project's"),
                Param::view(&["all", "active", "completed", "hidden"]),
                Param::sort(&["name", "project", "billing_rate", "created_at", "updated_at"]),
                Param::updated_since(),
            ],
        ),
        get("freeagent.task_get", "Get one task.", TASK, vec![]),
        create(
            "freeagent.task_create",
            "Add a task to a project.",
            TASK,
            "required: name; optional: is_billable, billing_rate, billing_period (hour, day), \
             currency, status (Active, Completed, Hidden)",
            vec![Param::url("project", "The project the task belongs to").required()],
        ),
        update(
            "freeagent.task_update",
            "Change a task (only the fields given change).",
            TASK,
            "the fields to change, as on freeagent.task_create",
        ),
        delete("freeagent.task_delete", "Delete a task.", TASK),
        list(
            "freeagent.timeslips_list",
            "List timeslips (logged time), paged. view=unbilled lists time not yet invoiced.",
            TIMESLIP,
            [
                vec![Param::view(&["all", "unbilled", "running"])],
                Param::from_to(),
                vec![
                    Param::updated_since(),
                    Param::url("user", "Only this user's"),
                    Param::url("task", "Only this task's"),
                    Param::url("project", "Only this project's"),
                    Param::flag("nested", "Include each timeslip's user, project and task in full"),
                ],
            ]
            .concat(),
        ),
        get("freeagent.timeslip_get", "Get one timeslip.", TIMESLIP, vec![]),
        create(
            "freeagent.timeslip_create",
            "Log time.",
            TIMESLIP,
            "required: task (url), user (url), project (url), dated_on, hours (decimal: 1h30 is \
             1.5); optional: comment",
            vec![],
        ),
        update(
            "freeagent.timeslip_update",
            "Change a timeslip (only the fields given change).",
            TIMESLIP,
            "the fields to change, as on freeagent.timeslip_create",
        ),
        delete("freeagent.timeslip_delete", "Delete a timeslip.", TIMESLIP),
        timer_tool(
            "freeagent.timeslip_timer_start",
            "Start a timeslip's timer.",
            Method::POST,
        ),
        timer_tool(
            "freeagent.timeslip_timer_stop",
            "Stop a timeslip's running timer, adding the time to it.",
            Method::DELETE,
        ),
    ]
}
