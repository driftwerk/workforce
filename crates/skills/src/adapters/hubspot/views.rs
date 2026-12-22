//! How an approval card shows a HubSpot write: the record it makes or
//! changes, by what names it.

use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

const PORTAL: &[&str] = &["/portal"];

pub(super) const CONTACT_CREATE: ViewSpec = ViewSpec {
    one: "add a contact",
    many: "add {n} contacts",
    service: "HubSpot",
    connection: PORTAL,
    fields: &[
        FieldSpec::new("First name", FieldKind::Text, &["/properties/firstname"]),
        FieldSpec::new("Last name", FieldKind::Text, &["/properties/lastname"]),
        FieldSpec::new("Email", FieldKind::Mono, &["/properties/email"]),
        FieldSpec::new("Company", FieldKind::Text, &["/properties/company"]),
    ],
    undo: Undo::Undoable,
};

pub(super) const CONTACT_UPDATE: ViewSpec = ViewSpec {
    one: "change a contact",
    many: "change {n} contacts",
    fields: &[
        FieldSpec::new("Contact", FieldKind::Mono, &["/id"]),
        FieldSpec::new("First name", FieldKind::Text, &["/properties/firstname"]),
        FieldSpec::new("Last name", FieldKind::Text, &["/properties/lastname"]),
        FieldSpec::new("Email", FieldKind::Mono, &["/properties/email"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const COMPANY_CREATE: ViewSpec = ViewSpec {
    one: "add a company",
    many: "add {n} companies",
    fields: &[
        FieldSpec::new("Name", FieldKind::Text, &["/properties/name"]),
        FieldSpec::new("Domain", FieldKind::Mono, &["/properties/domain"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const COMPANY_UPDATE: ViewSpec = ViewSpec {
    one: "change a company",
    many: "change {n} companies",
    fields: &[
        FieldSpec::new("Company", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Name", FieldKind::Text, &["/properties/name"]),
        FieldSpec::new("Domain", FieldKind::Mono, &["/properties/domain"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const DEAL_CREATE: ViewSpec = ViewSpec {
    one: "add a deal",
    many: "add {n} deals",
    fields: &[
        FieldSpec::new("Deal", FieldKind::Text, &["/properties/dealname"]),
        FieldSpec::new("Amount", FieldKind::Amount, &["/properties/amount"]),
        FieldSpec::new("Stage", FieldKind::Tag, &["/properties/dealstage"]),
        FieldSpec::new("Closes", FieldKind::Date, &["/properties/closedate"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const DEAL_UPDATE: ViewSpec = ViewSpec {
    one: "change a deal",
    many: "change {n} deals",
    fields: &[
        FieldSpec::new("Deal", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Name", FieldKind::Text, &["/properties/dealname"]),
        FieldSpec::new("Amount", FieldKind::Amount, &["/properties/amount"]),
        FieldSpec::new("Stage", FieldKind::Tag, &["/properties/dealstage"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const TICKET_CREATE: ViewSpec = ViewSpec {
    one: "open a ticket",
    many: "open {n} tickets",
    fields: &[
        FieldSpec::new("Subject", FieldKind::Text, &["/properties/subject"]),
        FieldSpec::new("Stage", FieldKind::Tag, &["/properties/hs_pipeline_stage"]),
        FieldSpec::new(
            "Priority",
            FieldKind::Tag,
            &["/properties/hs_ticket_priority"],
        ),
    ],
    ..CONTACT_CREATE
};

pub(super) const TICKET_UPDATE: ViewSpec = ViewSpec {
    one: "change a ticket",
    many: "change {n} tickets",
    fields: &[
        FieldSpec::new("Ticket", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Subject", FieldKind::Text, &["/properties/subject"]),
        FieldSpec::new("Stage", FieldKind::Tag, &["/properties/hs_pipeline_stage"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const NOTE_CREATE: ViewSpec = ViewSpec {
    one: "add a note",
    many: "add {n} notes",
    fields: &[
        FieldSpec::new("Note", FieldKind::Text, &["/body"]),
        FieldSpec::new("On", FieldKind::Mono, &["/associations"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const NOTE_UPDATE: ViewSpec = ViewSpec {
    one: "change a note",
    many: "change {n} notes",
    fields: &[
        FieldSpec::new("Note", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Text", FieldKind::Text, &["/body"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const NOTE_DELETE: ViewSpec = ViewSpec {
    one: "delete a note",
    many: "delete {n} notes",
    fields: &[FieldSpec::new("Note", FieldKind::Mono, &["/id"])],
    undo: Undo::Delete,
    ..CONTACT_CREATE
};

pub(super) const OBJECT_CREATE: ViewSpec = ViewSpec {
    one: "add a record",
    many: "add {n} records",
    fields: &[
        FieldSpec::new("Kind", FieldKind::Tag, &["/object_type"]),
        FieldSpec::new("Properties", FieldKind::Text, &["/properties"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const OBJECT_UPDATE: ViewSpec = ViewSpec {
    one: "change a record",
    many: "change {n} records",
    fields: &[
        FieldSpec::new("Kind", FieldKind::Tag, &["/object_type"]),
        FieldSpec::new("Record", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Properties", FieldKind::Text, &["/properties"]),
    ],
    ..CONTACT_CREATE
};

pub(super) const OBJECT_DELETE: ViewSpec = ViewSpec {
    one: "delete a record",
    many: "delete {n} records",
    fields: &[
        FieldSpec::new("Kind", FieldKind::Tag, &["/object_type"]),
        FieldSpec::new("Record", FieldKind::Mono, &["/id"]),
    ],
    undo: Undo::Delete,
    ..CONTACT_CREATE
};
