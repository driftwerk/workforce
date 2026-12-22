# DW-969 — Linear connector: labels, ticket lifecycle, projects, initiatives, documents

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Problem

The Linear connector has 26 tools. Through an agent a person can't manage labels, cancel / archive / delete tickets, manage projects, milestones, project updates or initiatives, and documents only half work:

- `document_list` and `document_search` paste `project_id` and the search text into the GraphQL document, with only `"` escaped. That is an injection hole. `issue_list` pastes its team, state, priority, assignee, project and parent filters the same way; they become variables too.
- `document_search` matches titles only.
- `document_get` passes a URL's whole `title-slug` segment, which `document(id:)` doesn't accept.

The skill definition is a hand-written 600-line copy of the schemas, and it drifts. Every tool is declared `allow`, `document_delete` included.

## How Linear writes are gated today, and what changes

- A skill's `default_policies` are **declarative only**: no hub code feeds them to the policy engine. They are the catalogue's statement of intent, as FreeAgent's are.
- Linear writes run where the hub's own policy lets them run:
  - Desk's computer gate asks below Full access.
  - The permission cascade's `@destructive` baseline asks for names with `delete` or `remove`, but only when the cascade is on.
- The one gate that holds on every hub is the tool's own requirement, `Tool::approval_requirement_for`. With `Requirement::Default` it asks a person every time, and an agent that acts on its own (Act fully) runs past it.

**Decision.** Every new tool declares an `Access`, the single source for its policy, `reach`, `effect` and approval:

| `Access` | Policy | Runtime |
|---|---|---|
| `Reads` | `allow` | `Reach::Reads`, `Effect::Connector { write: false }` |
| `Writes` | `allow` (as every Linear write is today) | `Effect::Connector { write: true }` |
| `Asks(reason)` | `require_approval` | `Effect::Connector { write: true }`, and `approval_requirement_for` returns the reason (`Requirement::Default`) |

`Asks` covers the destructive set:

- `label_delete`
- `issue_delete`
- `project_delete`
- `document_delete` (a behaviour change: it was `allow`)
- `initiative_delete`
- `issue_labels_bulk_update`

A bulk label change is its own tool because a policy is keyed by name. `label_ids` leaves `issue_bulk_update`; nothing calls it with labels.

Each `Access` must agree with `connector_binding::is_read(name)`, and a test pins that. On a read-only connection every write is then refused by name, as today.

## Architecture

The board-sync tools keep their structs, names, inputs and output shapes:

- `issue_*` (list, get, search, create, update, link, children, history)
- `comment_list`, `comment_add`
- `states_list`, `teams_list`, `members_list`
- `viewer`, `view_ordering`, `upload_read`

Their changes are additive, listed below.

Everything else is declared once, the way FreeAgent's tools are (DW-962), in `linear/tools/`, a directory beside `tools.rs`:

- `spec.rs`:
  - `Access`, `ToolSpec { name, description, schema, access, handler }`.
  - `Call { client, default_team, input }` and the `Handler` alias.
  - `Op`: a GraphQL operation as its root field, typed arguments and selection, which renders the document and checks `success`.
  - `Field`: a schema property and its GraphQL input key and kind, which builds both the schema and the input object, so neither is written twice.
  - `Page`: `first` / `after` / `includeArchived` and `{ nodes, pageInfo }` → `{ count, <key>, next_cursor }`.
  - The generic builders `by_id`, `create`, `update` and `list`.
  - `fenced`: wraps every outside-written text field (`description`, `content`, `body`, `quotedText`, `diffMarkdown`) wherever it sits in an answer, with `wrap_external_content`.
  - Reference resolution:
    - `issue_ids`: one aliased query that resolves 1–50 identifiers to UUIDs, de-duplicated, refusing more than 50 so a batch is never applied in part.
    - `slug_of`: the slug in a project, document or initiative URL, the part after the last `-` of the segment after `/project/`, `/document/` or `/initiative/`.
    - `entity_id`: a UUID as it is, else the slug looked up to a UUID.
- `labels.rs`, `issues.rs`, `projects.rs`, `initiatives.rs`, `documents.rs`: each a `specs()` list.
- `mod.rs` keeps `LinearSpecTool`, the one `Tool` for every spec. Its `execute` resolves the workspace exactly as the struct tools do (`resolve_client`: an explicit `workspace`, then the ticket prefix of `identifier` / `identifiers`), then runs the handler.

`LinearSkill::tools()`, `tool_names()`, `definition()`, `READ_TOOLS` and `WRITE_TOOLS` all come from one list: the struct tools (`STRUCT_TOOLS`, by name) followed by `tools::specs()`.

- `definition()` builds every tool against an empty instance set and reads its name, description and schema from the tool itself. Its policy is `require_approval` exactly when the tool holds itself for approval.
- `READ_TOOLS` becomes `read_tools()` (struct reads plus `Access::Reads` specs). Its two callers in `adapters/mod.rs` extend from it.
- The hub's `static_skill_tool_names("linear")`, and through it Desk's tool listing, the remote MCP surface and the connector-access table, pick every tool up from `tool_names()`.

## Tools

Mutation and query names and inputs are from Linear's published schema (`packages/sdk/src/schema.graphql`).

**Labels**

- `labels_list` (R). Filters:
  - `team_id`: the team's labels and workspace labels;
  - `workspace_only`;
  - `parent_id`: a group's children;
  - `groups_only`;
  - `name`;
  - `include_archived`, `limit` (≤250), `after`.
- `label_create`. Takes `name`, `color`, `description`, `team_id`, `parent_id`, `is_group` and `group_type` (`issueLabelCreate`). Without `team_id` it makes a workspace label.
- `label_update` (`issueLabelUpdate`). `parent_id: null` takes a label out of its group.
- `label_retire` / `label_restore`: Linear's archive for a label, which keeps it on tickets.
- `label_delete` (Asks): permanent, and says so.
- `issue_labels_update`. One ticket, with `add` / `remove` (`addedLabelIds` / `removedLabelIds`) or `set` (`labelIds`), through `issueUpdate`. `set` excludes the other two.
- `issue_labels_bulk_update` (Asks): the same for 1–50 tickets through `issueBatchUpdate`, as one transaction.

**Tickets**

- `issue_cancel`:
  - It moves the ticket to its team's `canceled`-type state: `state_id` if given, else the one with the lowest position that isn't the team's duplicate state. It refuses clearly when the team has none.
  - Then it posts the optional `comment`. A failed comment reports that the cancel already happened.
- `issue_archive` and `issue_unarchive`. `issueUnarchive` also restores a trashed ticket, and its description says so.
- `issue_delete` (Asks): `issueDelete` to the 30-day trash. `permanentlyDelete` is never sent.
- `issue_bulk_update` (moved to a spec). Takes state, priority, assignee, project, project milestone, cycle, estimate, due date and parent on 1–50 tickets. `null` or `""` clears a nullable one. This is how tickets join or leave a project or milestone, and the project tools' descriptions point to it.
- `issue_relation_delete`: removes the relation(s) between two tickets, optionally of one `type`, found in either direction.
- `issue_subscribe` / `issue_unsubscribe`: a `user_id` or `user_email`, else the key's own user.
- `comment_update`, `comment_delete`, `comment_resolve` (optional `resolving_comment_id`), `comment_unresolve`.
- `attachment_link` (`attachmentLinkURL`) and `attachment_delete`.
- `cycles_list` (R). Takes the team (default team) and `which`: active / next / previous / future / past / all.
- Struct tools, additive changes:
  - `issue_create` and `issue_update` gain `due_date`, `estimate`, `cycle_id`, `parent_id`, `project_milestone_id` and `subscriber_ids`.
  - `issue_update` also gains `team_id`, and `null` / `""` clears a nullable id (`project_id` included).
  - `issue_get` adds `projectMilestone`, `subscribers` and its cycle's `id`.
  - `comment_list` adds `resolvedAt` and `resolvingUser`.

**Projects**

- `project_list` (R). Filters: `team_id`, `status_type`, `initiative_id`, `name`, `include_archived`, `limit`, `after`. It reads `status` in place of the deprecated `state`.
- `project_get` (R): by UUID, slug or URL. It returns:
  - `content`;
  - lead, members, teams and labels;
  - milestones;
  - relations both ways, with ids;
  - initiatives;
  - the last update.
- `project_create`. Takes `name`, `team_ids` (the default team if omitted), `description` (summary), `content` (markdown), `lead_id`, `member_ids`, `start_date`, `target_date`, `status_id`, `priority`, `icon`, `color` and `label_ids`.
- `project_update`: the same fields.
- `project_archive` and `project_unarchive` (which also restores from trash).
- `project_delete` (Asks): to the trash.
- `project_statuses_list` (R).
- `project_milestone_create`, `project_milestone_update` (`project_id` moves it) and `project_milestone_delete`.
- `project_updates_list` (R).
- `project_update_create` and `project_update_edit` (body, health: onTrack / atRisk / offTrack).
- `project_update_archive` / `project_update_unarchive`. `projectUpdateDelete` is deprecated.
- `project_relation_create` (type `dependency`, with start / end / milestone anchors) and `project_relation_delete`.

**Initiatives**

- `initiatives_list` (R) and `initiative_get` (R).
- `initiative_create` and `initiative_update`.
- `initiative_archive` and `initiative_unarchive`.
- `initiative_delete` (Asks).
- `initiative_projects_update`: `add` / `remove` projects. Removal finds the link through the project's `initiativeToProjects`.

**Documents**

- `document_get` (R): by UUID, slug or URL, with:
  - full markdown `content`;
  - project, initiative, team, issue and parent document;
  - `archivedAt` and `trashed`.
- `document_list` (R). Filters, as typed `DocumentFilter` variables: `project_id`, `initiative_id`, `team_id`, `creator_id`, `updated_since`, `title`. Also `include_archived`, `limit`, `after`, newest change first.
- `document_search` (R). Uses `searchDocuments(term)`, which matches content too, narrowed by team, project or initiative, with paging.
- `document_create`: in exactly one of project, initiative, team, issue or a parent document.
- `document_update`. Takes title, content, icon and color. Moving it to another project, initiative, team, issue or parent takes at most one of those.
- `document_delete` (Asks): Linear's archive, to the trash.
- `document_unarchive`: restores it.

## Edge cases

- Empty update: refused before any request, naming the fields.
- Unknown choice values: refused with the allowed values.
- `""` for an id on create: dropped.
- More than 50 tickets: refused. Duplicate identifiers: collapsed.
- A ticket not found: named.
- `success: false`: an error naming the action.
- A GraphQL error: surfaced through `ToolResult::from_report`, and a rate limit keeps its typed signal.
- URL with a trailing view (`/overview`, `/issues`) or a query: the slug is still found. Anything that isn't a Linear URL is used as an id as given.
- No string is ever interpolated into a GraphQL document. Every value goes in `variables`.

## Code rules

- No todos and no partial implementations.
- No comments beyond the few that are absolutely needed.
- No duplication: every new tool is a declaration over the shared builders, and definition, names and read lists are derived.

## Tests

- **Every spec tool**, with wiremock: the operation's root field and its exact `variables`, and the answer's shape, outside text fenced.
- **Refusals:** an empty update, a bad choice, >50 tickets, a document with two containers, cancel with no canceled state, and cancel whose comment fails.
- **Struct tools:** `issue_create` and `issue_update` send the new fields, and clear with `null`.
- **The injection holes are closed:** a quote or a backslash in the search text, or in an `issue_list` filter, arrives as a variable.
- **`slug_of`:** URL forms.
- **Policy:**
  - `Asks` is exactly the destructive set, and those tools hold for approval;
  - every other tool is `allow`;
  - `Access` agrees with `is_read` for every tool;
  - `definition()` lists `tool_names()`;
  - `tools()` registers them in that order.
- **Hub:** `connector_access` lists every Linear read.
- **Schema:** every query and mutation document is validated against Linear's published schema with `graphql` (a scratch check outside the repo, before the PR).
