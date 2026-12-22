# Linear Skill

Agent-callable tools for the Linear GraphQL API: tickets, comments, labels, projects (milestones, updates, dependencies), initiatives, documents, cycles, teams, workflow states and members.

## Authentication

Authentication uses a Linear API key (no Bearer prefix). Configure via:

- Environment variable: `LINEAR_API_KEY`
- Secrets vault: `skills/linear/api_key`, or `skills/linear/workspaces/{name}/api_key` per workspace

## Multi-workspace support

Every tool takes an optional `workspace`. When it is left out, a ticket identifier's team prefix routes the call, and then the default workspace is used.

## Approval

Reads and ordinary writes run under the hub's own policy. These ask a person before every call, and an agent that acts on its own (Act fully) runs past them:

- `linear.label_delete`: permanent.
- `linear.issue_delete`, `linear.project_delete`, `linear.initiative_delete`, `linear.document_delete`: to the trash.
- `linear.issue_labels_bulk_update`.

## Tools

| Area | Tools |
|------|-------|
| Tickets | `issue_list`, `issue_get`, `issue_search`, `issue_children`, `issue_history`, `issue_create`, `issue_update`, `issue_bulk_update` (≤50 tickets, all or none), `issue_cancel`, `issue_archive`, `issue_unarchive` (also restores from trash), `issue_delete` |
| Relations, people, links | `issue_link`, `issue_relation_delete`, `issue_subscribe`, `issue_unsubscribe`, `attachment_link`, `attachment_delete` |
| Comments | `comment_list`, `comment_add`, `comment_update`, `comment_delete`, `comment_resolve`, `comment_unresolve` |
| Labels | `labels_list`, `label_create`, `label_update`, `label_retire`, `label_restore`, `label_delete`, `issue_labels_update`, `issue_labels_bulk_update` |
| Projects | `project_list`, `project_get`, `project_create`, `project_update`, `project_archive`, `project_unarchive`, `project_delete`, `project_statuses_list` |
| Milestones, updates, dependencies | `project_milestone_create`, `project_milestone_update`, `project_milestone_delete`, `project_updates_list`, `project_update_create`, `project_update_edit`, `project_update_archive`, `project_update_unarchive`, `project_relation_create`, `project_relation_delete` |
| Initiatives | `initiatives_list`, `initiative_get`, `initiative_create`, `initiative_update`, `initiative_archive`, `initiative_unarchive`, `initiative_delete`, `initiative_projects_update` |
| Documents | `document_get`, `document_list`, `document_search`, `document_create`, `document_update`, `document_delete`, `document_unarchive` |
| Workspace | `teams_list`, `states_list`, `members_list`, `cycles_list`, `viewer`, `workspaces`, `view_ordering`, `upload_read` |

### Tickets in projects and milestones

`issue_bulk_update` with `project_id` or `project_milestone_id` adds tickets to a project or milestone. Pass `null` or `""` to take them out.

### Documents

- A document lives in exactly one place: a project, an initiative, a team, a ticket, or under another document. `document_update` moves it.
- `document_get` takes an id, the slug, or the Linear URL.
- `document_delete` is Linear's archive. It moves the document and its pages to the trash, and `document_unarchive` restores them.
- `content` is the document's whole text as Markdown, in both directions.

### Lists

The label, cycle, project, project status, project update, initiative and document lists take `limit`, `after` and `include_archived`, and answer `next_cursor` when there is another page. `issue_list` answers `page_info` instead.

## Content safety

Text other people wrote is wrapped as outside content: descriptions, document and project content, comment and update bodies.
