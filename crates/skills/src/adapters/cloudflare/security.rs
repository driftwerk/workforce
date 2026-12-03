use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::client::{account_tag, said, CloudflareError, Session};
use super::graphql::{self, Answer};
use super::tools::{domain, no_zone_named, text, zone_filters};
use crate::adapters::utils::{coerce_to_u64, wrap_field};
use CloudflareError::{Failed, Invalid, Refused};

const SOURCE: &str = "cloudflare_security";
const LAG: TimeDelta = TimeDelta::minutes(5);
const HELD_WINDOWS: i32 = 4;
const BASELINE: TimeDelta = TimeDelta::hours(24);
const LIMIT: usize = 10_000;
const EXPLAINS: f64 = 0.8;
const MAX_PER_KIND: usize = 5;
const NO_PLAN: &str = "does not have access to the path";
const BENIGN: &[&str] = &[
    "skip",
    "allow",
    "bypass",
    "challenge_solved",
    "challenge_bypassed",
    "jschallenge_solved",
    "jschallenge_bypassed",
    "managed_challenge_non_interactive_solved",
    "managed_challenge_interactive_solved",
    "managed_challenge_bypassed",
    "precursor_interstitial_page_solved",
    "precursor_interstitial_page_bypassed",
    "precursor_interstitial_page_issuance_withheld",
];
const MITIGATED: &[&str] = &[
    "block",
    "drop",
    "connection_close",
    "force_connection_close",
    "challenge",
    "jschallenge",
    "managed_challenge",
    "challenge_failed",
    "jschallenge_failed",
    "managed_challenge_failed",
    "precursor_interstitial_page_issued",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sensitivity {
    Low,
    Medium,
    High,
}

impl Sensitivity {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    fn factor(self, kind: Kind) -> f64 {
        match (self, kind.by_peak()) {
            (Self::Low, true) => 3.0,
            (Self::Low, false) => 10.0,
            (Self::Medium, true) => 2.0,
            (Self::Medium, false) => 5.0,
            (Self::High, true) => 1.5,
            (Self::High, false) => 3.0,
        }
    }

    fn floor_per_15_minutes(self, kind: Kind, outcome: Outcome) -> u64 {
        let medium = match (outcome, kind) {
            (Outcome::Mitigated, Kind::Asn) => 6_000,
            (Outcome::Mitigated, _) => 3_000,
            (Outcome::Passed, Kind::Action) => 50,
            (Outcome::Passed, Kind::Rule) => 30,
            (Outcome::Passed, Kind::Ip) => 100,
            (Outcome::Passed, Kind::Asn) => 1_000,
        };
        match self {
            Self::Low => medium * 2,
            Self::Medium => medium,
            Self::High => medium / 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Action,
    Rule,
    Ip,
    Asn,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Action => "action",
            Self::Rule => "rule",
            Self::Ip => "ip",
            Self::Asn => "asn",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Self::Action => "actions",
            Self::Rule => "rules",
            Self::Ip => "IPs",
            Self::Asn => "networks",
        }
    }

    fn by_peak(self) -> bool {
        matches!(self, Self::Action | Self::Rule)
    }

    fn usual(self) -> &'static str {
        match self.by_peak() {
            true => "busiest",
            false => "average",
        }
    }

    fn dimensions(self, dataset: &Dataset) -> Vec<&'static str> {
        let own: &[&'static str] = match self {
            Self::Action => &[],
            Self::Rule => &["ruleId", "description"],
            Self::Ip => &["clientIP"],
            Self::Asn => &["clientAsn", "clientASNDescription"],
        };
        let sourced = self.by_peak() || !dataset.quiet.is_empty();
        own.iter()
            .copied()
            .chain([dataset.action])
            .chain(sourced.then_some(dataset.source))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Passed,
    Mitigated,
}

impl Outcome {
    fn of(action: &str) -> Option<Self> {
        match action {
            benign if spelled(BENIGN, benign) => None,
            mitigated if spelled(MITIGATED, mitigated) => Some(Self::Mitigated),
            _ => Some(Self::Passed),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Mitigated => "mitigated",
        }
    }

    fn verb(self, action: &str) -> String {
        match self {
            Self::Passed if action == "log" => "matched but let through".to_string(),
            Self::Passed => format!("let through ({action})"),
            Self::Mitigated if action.contains("challenge") || action.contains("interstitial") => {
                "challenged".to_string()
            }
            Self::Mitigated => "blocked".to_string(),
        }
    }
}

fn spelled(names: &[&str], action: &str) -> bool {
    names.iter().any(|name| bare(name).eq(bare(action)))
}

fn bare(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars().filter(|&c| c != '_')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bucket {
    Five,
    Fifteen,
    Hour,
}

impl Bucket {
    fn of(minutes: u64) -> Option<Self> {
        match minutes {
            5 => Some(Self::Five),
            15 => Some(Self::Fifteen),
            60 => Some(Self::Hour),
            _ => None,
        }
    }

    fn minutes(self) -> u64 {
        match self {
            Self::Five => 5,
            Self::Fifteen => 15,
            Self::Hour => 60,
        }
    }

    fn dimension(self) -> &'static str {
        match self {
            Self::Five => "datetimeFiveMinutes",
            Self::Fifteen => "datetimeFifteenMinutes",
            Self::Hour => "datetimeHour",
        }
    }

    fn span(self) -> TimeDelta {
        TimeDelta::minutes(self.minutes() as i64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    held_from: DateTime<Utc>,
    base_from: DateTime<Utc>,
    bucket: Bucket,
}

impl Window {
    fn ending(now: DateTime<Utc>, bucket: Bucket) -> Self {
        let span = bucket.span();
        let lagged = now - LAG;
        let into_slot = TimeDelta::seconds(lagged.timestamp().rem_euclid(span.num_seconds()))
            + TimeDelta::nanoseconds(lagged.timestamp_subsec_nanos().into());
        let to = lagged - into_slot;
        let held_from = to - span * HELD_WINDOWS;
        Self {
            from: to - span,
            to,
            held_from,
            base_from: held_from - BASELINE,
            bucket,
        }
    }

    fn holds(&self, at: Option<DateTime<Utc>>) -> bool {
        at.is_some_and(|at| self.held_from <= at && at < self.to)
    }

    fn bases(&self, kind: Kind, at: Option<DateTime<Utc>>) -> bool {
        !kind.by_peak() || at.is_some_and(|at| self.base_from <= at && at < self.held_from)
    }

    fn usual(&self, kind: Kind, busiest: u64) -> f64 {
        match kind.by_peak() {
            true => busiest as f64,
            false => busiest as f64 * self.bucket.minutes() as f64 / BASELINE.num_minutes() as f64,
        }
    }
}

struct Dataset {
    node: &'static str,
    action: &'static str,
    source: &'static str,
    kinds: &'static [Kind],
    quiet: &'static [&'static str],
    coverage: Option<&'static str>,
}

const FIREWALL: Dataset = Dataset {
    node: "firewallEventsAdaptiveGroups",
    action: "action",
    source: "source",
    kinds: &[Kind::Action, Kind::Rule, Kind::Ip, Kind::Asn],
    quiet: &[],
    coverage: None,
};

const REQUESTS: Dataset = Dataset {
    node: "httpRequestsAdaptiveGroups",
    action: "securityAction",
    source: "securitySource",
    kinds: &[Kind::Action, Kind::Ip, Kind::Asn],
    quiet: &["unknown", ""],
    coverage: Some("Free plan: final actions only; no rule ids or log matches"),
};

impl Dataset {
    fn outcome(&self, action: &str) -> Option<Outcome> {
        match self.quiet.contains(&action) {
            true => None,
            false => Outcome::of(action),
        }
    }

    fn benign(&self) -> Vec<&'static str> {
        BENIGN.iter().chain(self.quiet).copied().collect()
    }
}

#[derive(Clone, Copy)]
enum Span {
    Held,
    Base,
}

impl Span {
    const BOTH: [Span; 2] = [Span::Held, Span::Base];

    fn alias(self, kind: Kind) -> String {
        let span = match self {
            Self::Held => "held",
            Self::Base => "base",
        };
        format!("{}_{span}", kind.name())
    }

    fn range(self) -> (&'static str, &'static str) {
        match self {
            Self::Held => ("$heldFrom", "$to"),
            Self::Base => ("$baseFrom", "$heldFrom"),
        }
    }

    fn bucketed(self, kind: Kind) -> bool {
        matches!(self, Self::Held) || kind.by_peak()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Zone {
    Tag(String),
    Named(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Ask {
    zone: Zone,
    window: Window,
    sensitivity: Sensitivity,
}

struct Resolved {
    tag: String,
    name: Option<String>,
}

impl Resolved {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.tag)
    }
}

enum Read {
    Rows(Value),
    NoPlan,
}

struct Rows {
    held: Vec<Row>,
    base: Vec<Row>,
}

struct Row {
    count: u64,
    dims: Value,
}

#[derive(Debug, Clone, PartialEq)]
enum Subject {
    Action {
        action: String,
        source: String,
    },
    Rule {
        source: String,
        rule_id: String,
        description: String,
    },
    Ip(String),
    Asn {
        asn: String,
        name: String,
    },
}

struct Acc {
    outcome: Outcome,
    subject: Subject,
    actions: BTreeMap<String, u64>,
    buckets: BTreeMap<DateTime<Utc>, u64>,
}

struct Keyed {
    id: String,
    outcome: Outcome,
    subject: Subject,
    action: String,
    at: Option<DateTime<Utc>>,
    count: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct Finding {
    id: String,
    outcome: Outcome,
    subject: Subject,
    actions: BTreeMap<String, u64>,
    events: u64,
    usual: f64,
    bar: u64,
    peak_at: DateTime<Utc>,
    ongoing: bool,
}

#[derive(Debug, PartialEq)]
enum Reported {
    One(Finding),
    Many(Vec<Finding>),
}

fn ask(input: &Value, now: DateTime<Utc>) -> Result<Ask, CloudflareError> {
    let zone = text(input, "zone")
        .map(|raw| account_tag(raw).map_or_else(|_| Zone::Named(domain(raw)), Zone::Tag))
        .filter(|zone| !matches!(zone, Zone::Named(name) if name.is_empty()))
        .ok_or_else(|| {
            Invalid(
                "zone is required: the zone's id from cloudflare.zones_list, or its domain".into(),
            )
        })?;
    let given = |key: &str| input.get(key).filter(|value| !value.is_null());
    let bucket = given("minutes")
        .map_or(Some(Bucket::Fifteen), |minutes| {
            coerce_to_u64(minutes).and_then(Bucket::of)
        })
        .ok_or_else(|| Invalid("minutes must be 5, 15 or 60".into()))?;
    let sensitivity = given("sensitivity")
        .map_or(Some(Sensitivity::Medium), |value| {
            value.as_str().and_then(Sensitivity::parse)
        })
        .ok_or_else(|| Invalid("sensitivity must be low, medium or high".into()))?;
    Ok(Ask {
        zone,
        window: Window::ending(now, bucket),
        sensitivity,
    })
}

pub async fn run(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Value, CloudflareError> {
    let ask = ask(input, now)?;
    let zone = resolve(session, &ask.zone).await?;
    let (dataset, data) = match read(session, &FIREWALL, &zone.tag, &ask.window).await? {
        Read::Rows(data) => (&FIREWALL, data),
        Read::NoPlan => match read(session, &REQUESTS, &zone.tag, &ask.window).await? {
            Read::Rows(data) => (&REQUESTS, data),
            Read::NoPlan => return Err(Refused(format!(
                "{}'s plan has neither grouped firewall events nor adaptive request analytics: cloudflare.analytics_query with httpRequests1dGroups shows daily threat counts",
                zone.label()
            ))),
        },
    };
    rows(&data, dataset).map(|by_kind| report(&ask, &zone, dataset, &by_kind))
}

async fn resolve(session: &Session, zone: &Zone) -> Result<Resolved, CloudflareError> {
    let name = match zone {
        Zone::Tag(tag) => {
            return Ok(Resolved {
                tag: tag.clone(),
                name: None,
            })
        }
        Zone::Named(name) => name,
    };
    let page = session
        .list("/zones", &zone_filters(session, Some(name), None)?)
        .await?;
    match page.result.as_slice() {
        [one] => account_tag(one["id"].as_str().unwrap_or_default())
            .map(|tag| Resolved {
                tag,
                name: Some(name.clone()),
            })
            .map_err(|_| Failed(format!("Cloudflare listed {name} without a zone id"))),
        [] => Err(Invalid(no_zone_named(name))),
        _ => Err(Invalid(format!(
            "{} zones this token can read are named {name}: pass the id of the one to watch, from cloudflare.zones_list",
            page.total_count
        ))),
    }
}

async fn read(
    session: &Session,
    dataset: &Dataset,
    tag: &str,
    window: &Window,
) -> Result<Read, CloudflareError> {
    let body = session
        .graphql(
            &query(dataset, window.bucket),
            &variables(tag, window, dataset),
        )
        .await?;
    let refused = body["errors"]
        .as_array()
        .filter(|errors| !errors.is_empty())
        .map(|errors| match errors.iter().all(lacks_plan) {
            true => Ok(Read::NoPlan),
            false => Err(Failed(said(errors).unwrap_or_else(|| {
                "Cloudflare answered with errors it didn't explain".to_string()
            }))),
        });
    match refused {
        Some(refused) => refused,
        None => match graphql::answer(body)? {
            Answer::Rows { data, .. } => Ok(Read::Rows(data)),
            Answer::Nothing(message) => Err(Invalid(message.to_string())),
        },
    }
}

fn lacks_plan(error: &Value) -> bool {
    error["message"]
        .as_str()
        .is_some_and(|message| message.contains(NO_PLAN))
}

fn query(dataset: &Dataset, bucket: Bucket) -> String {
    let nodes = dataset
        .kinds
        .iter()
        .flat_map(|&kind| Span::BOTH.map(|span| node(dataset, bucket, kind, span)))
        .collect::<Vec<_>>()
        .join(" ");
    format!("query($zoneTag: string, $baseFrom: Time, $heldFrom: Time, $to: Time, $benign: [string!]) {{ viewer {{ zones(filter: {{zoneTag: $zoneTag}}) {{ {nodes} }} }} }}")
}

fn node(dataset: &Dataset, bucket: Bucket, kind: Kind, span: Span) -> String {
    let (from, to) = span.range();
    let fields = kind
        .dimensions(dataset)
        .into_iter()
        .chain(span.bucketed(kind).then(|| bucket.dimension()))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{alias}: {node}(limit: {LIMIT}, filter: {{datetime_geq: {from}, datetime_lt: {to}, {action}_notin: $benign}}, orderBy: [count_DESC]) {{ count dimensions {{ {fields} }} }}",
        alias = span.alias(kind),
        node = dataset.node,
        action = dataset.action,
    )
}

fn variables(tag: &str, window: &Window, dataset: &Dataset) -> Value {
    json!({
        "zoneTag": tag,
        "baseFrom": stamp(window.base_from),
        "heldFrom": stamp(window.held_from),
        "to": stamp(window.to),
        "benign": dataset.benign(),
    })
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn rows(data: &Value, dataset: &Dataset) -> Result<BTreeMap<Kind, Rows>, CloudflareError> {
    let zone = &data["viewer"]["zones"][0];
    let node = |kind: Kind, span: Span| {
        let alias = span.alias(kind);
        zone[&alias]
            .as_array()
            .map(|rows| rows.iter().map(Row::of).collect())
            .ok_or_else(|| Failed(format!("Cloudflare's answer has no {alias}")))
    };
    dataset
        .kinds
        .iter()
        .map(|&kind| {
            Ok((
                kind,
                Rows {
                    held: node(kind, Span::Held)?,
                    base: node(kind, Span::Base)?,
                },
            ))
        })
        .collect()
}

impl Row {
    fn of(row: &Value) -> Self {
        Self {
            count: coerce_to_u64(&row["count"]).unwrap_or(0),
            dims: row["dimensions"].clone(),
        }
    }
}

fn keyed(kind: Kind, dataset: &Dataset, bucket: Bucket, row: &Row) -> Option<Keyed> {
    let dim = |name: &str| scalar(&row.dims[name]);
    let named = |name: &str| dim(name).filter(|value| !value.is_empty());
    let raw_action = dim(dataset.action).unwrap_or_default().to_lowercase();
    let outcome = dataset.outcome(&raw_action)?;
    let raw_source = dim(dataset.source).unwrap_or_default().to_lowercase();
    if dataset.quiet.contains(&raw_source.as_str()) {
        return None;
    }
    let action = token(&raw_action);
    let source = token(&raw_source);
    let subject = match kind {
        Kind::Action => Some(Subject::Action {
            action: action.clone(),
            source,
        }),
        Kind::Rule => named("ruleId").map(|rule| Subject::Rule {
            source,
            rule_id: token(&rule),
            description: dim("description").unwrap_or_default(),
        }),
        Kind::Ip => named("clientIP").map(|ip| Subject::Ip(address(&ip))),
        Kind::Asn => named("clientAsn").map(|asn| Subject::Asn {
            asn: number(&asn),
            name: dim("clientASNDescription").unwrap_or_default(),
        }),
    }?;
    Some(Keyed {
        id: subject.id(outcome),
        outcome,
        subject,
        action,
        at: dim(bucket.dimension())
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
            .map(|at| at.with_timezone(&Utc)),
        count: row.count,
    })
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn token(raw: &str) -> String {
    let lowered = raw.trim().to_lowercase();
    let plain = (1..=64).contains(&lowered.len())
        && lowered
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.:-".contains(&b));
    match plain {
        true => lowered,
        false => hashed(&lowered),
    }
}

fn address(raw: &str) -> String {
    raw.parse::<IpAddr>()
        .map_or_else(|_| hashed(raw), |ip| ip.to_string())
}

fn number(raw: &str) -> String {
    match raw.bytes().all(|b| b.is_ascii_digit()) {
        true => raw
            .parse::<u32>()
            .map_or_else(|_| hashed(raw), |asn| asn.to_string()),
        false => hashed(raw),
    }
}

fn hashed(raw: &str) -> String {
    Sha256::digest(raw.to_lowercase().as_bytes())
        .iter()
        .take(8)
        .fold("h".to_string(), |hex, b| format!("{hex}{b:02x}"))
}

impl Subject {
    fn kind(&self) -> Kind {
        match self {
            Self::Action { .. } => Kind::Action,
            Self::Rule { .. } => Kind::Rule,
            Self::Ip(_) => Kind::Ip,
            Self::Asn { .. } => Kind::Asn,
        }
    }

    fn id(&self, outcome: Outcome) -> String {
        let parts = match self {
            Self::Action { action, source } => format!("{action}:{source}"),
            Self::Rule {
                source, rule_id, ..
            } => format!("{source}:{rule_id}"),
            Self::Ip(ip) => ip.clone(),
            Self::Asn { asn, .. } => asn.clone(),
        };
        format!("{}:{}:{parts}", self.kind().name(), outcome.name())
    }

    fn fields(&self) -> Vec<(&'static str, Value)> {
        match self {
            Self::Action { action, source } => {
                vec![("action", json!(action)), ("source", json!(source))]
            }
            Self::Rule {
                source,
                rule_id,
                description,
            } => vec![
                ("source", json!(source)),
                ("rule_id", json!(rule_id)),
                ("rule", wrap_field(Some(&json!(description)), SOURCE)),
            ],
            Self::Ip(ip) => vec![("ip", json!(ip))],
            Self::Asn { asn, name } => vec![
                ("asn", json!(asn)),
                ("asn_name", wrap_field(Some(&json!(name)), SOURCE)),
            ],
        }
    }

    fn spoken(&self) -> String {
        match self {
            Self::Action { action, source } => format!("{action} by {source}"),
            Self::Rule {
                source, rule_id, ..
            } => match rule_id.char_indices().nth(8) {
                Some((cut, _)) => format!("rule {}… ({source})", &rule_id[..cut]),
                None => format!("rule {rule_id} ({source})"),
            },
            Self::Ip(ip) => format!("IP {ip}"),
            Self::Asn { asn, .. } if asn.bytes().all(|b| b.is_ascii_digit()) => {
                format!("network AS{asn}")
            }
            Self::Asn { asn, .. } => format!("network {asn}"),
        }
    }
}

fn held<'a>(
    kind: Kind,
    dataset: &'a Dataset,
    rows: &'a Rows,
    window: &'a Window,
) -> impl Iterator<Item = Keyed> + 'a {
    rows.held
        .iter()
        .filter_map(move |row| keyed(kind, dataset, window.bucket, row))
        .filter(|keyed| window.holds(keyed.at))
}

fn findings(
    kind: Kind,
    dataset: &Dataset,
    rows: &Rows,
    window: &Window,
    sensitivity: Sensitivity,
) -> Vec<Finding> {
    let base = rows
        .base
        .iter()
        .filter_map(|row| keyed(kind, dataset, window.bucket, row))
        .filter(|keyed| window.bases(kind, keyed.at))
        .fold(
            BTreeMap::<String, BTreeMap<Option<DateTime<Utc>>, u64>>::new(),
            |mut base, keyed| {
                *base
                    .entry(keyed.id)
                    .or_default()
                    .entry(keyed.at)
                    .or_default() += keyed.count;
                base
            },
        );
    let cut = (rows.base.len() >= LIMIT)
        .then(|| rows.base.iter().map(|row| row.count).min())
        .flatten();
    held(kind, dataset, rows, window)
        .fold(BTreeMap::<String, Acc>::new(), |mut held, keyed| {
            let acc = held.entry(keyed.id).or_insert_with(|| Acc {
                outcome: keyed.outcome,
                subject: keyed.subject,
                actions: BTreeMap::new(),
                buckets: BTreeMap::new(),
            });
            *acc.actions.entry(keyed.action).or_default() += keyed.count;
            if let Some(at) = keyed.at {
                *acc.buckets.entry(at).or_default() += keyed.count;
            }
            held
        })
        .into_iter()
        .filter_map(|(id, acc)| {
            let busiest = base
                .get(&id)
                .and_then(|buckets| buckets.values().max().copied())
                .or(cut)
                .unwrap_or(0);
            acc.judged(id, window, sensitivity, window.usual(kind, busiest))
        })
        .collect()
}

fn bar(kind: Kind, outcome: Outcome, sensitivity: Sensitivity, bucket: Bucket, usual: f64) -> u64 {
    let floor = (sensitivity.floor_per_15_minutes(kind, outcome) * bucket.minutes()).div_ceil(15);
    floor.max((sensitivity.factor(kind) * usual).ceil() as u64)
}

impl Acc {
    fn judged(
        self,
        id: String,
        window: &Window,
        sensitivity: Sensitivity,
        usual: f64,
    ) -> Option<Finding> {
        let bar = bar(
            self.subject.kind(),
            self.outcome,
            sensitivity,
            window.bucket,
            usual,
        );
        let (&peak_at, &events) = self
            .buckets
            .iter()
            .max_by_key(|&(at, events)| (*events, *at))?;
        (events >= bar).then(|| Finding {
            id,
            outcome: self.outcome,
            ongoing: self.buckets.get(&window.from).is_some_and(|n| *n >= bar),
            subject: self.subject,
            actions: self.actions,
            events,
            usual,
            bar,
            peak_at,
        })
    }
}

fn explained(found: Vec<Finding>) -> Vec<Finding> {
    let kept: Vec<bool> = found
        .iter()
        .map(|finding| !found.iter().any(|rule| rule.explains(finding)))
        .collect();
    found
        .into_iter()
        .zip(kept)
        .filter_map(|(finding, kept)| kept.then_some(finding))
        .collect()
}

fn collapsed(found: Vec<Finding>) -> Vec<Reported> {
    found
        .into_iter()
        .fold(
            BTreeMap::<(Outcome, Kind), Vec<Finding>>::new(),
            |mut groups, finding| {
                groups
                    .entry((finding.outcome, finding.subject.kind()))
                    .or_default()
                    .push(finding);
                groups
            },
        )
        .into_values()
        .flat_map(|mut group| match group.len() > MAX_PER_KIND {
            true => {
                group.sort_by(|a, b| b.events.cmp(&a.events).then_with(|| a.id.cmp(&b.id)));
                vec![Reported::Many(group)]
            }
            false => group.into_iter().map(Reported::One).collect(),
        })
        .collect()
}

impl Finding {
    fn held_events(&self) -> u64 {
        self.actions.values().sum()
    }

    fn explains(&self, action: &Finding) -> bool {
        match (&self.subject, &action.subject) {
            (
                Subject::Rule {
                    source: rule_source,
                    ..
                },
                Subject::Action {
                    action: name,
                    source,
                },
            ) => {
                rule_source == source
                    && self.outcome == action.outcome
                    && self.actions.get(name).is_some_and(|&events| {
                        events as f64 >= EXPLAINS * action.held_events() as f64
                    })
            }
            _ => false,
        }
    }

    fn fields(&self) -> Map<String, Value> {
        let kind = self.subject.kind();
        let actions = (kind != Kind::Action)
            .then(|| ("actions", json!(self.actions.keys().collect::<Vec<_>>())));
        [
            ("id", json!(self.id)),
            ("kind", json!(kind.name())),
            ("outcome", json!(self.outcome.name())),
        ]
        .into_iter()
        .chain(self.subject.fields())
        .chain(actions)
        .chain([
            ("events", json!(self.events)),
            ("usual", json!(tenths(self.usual))),
            ("basis", json!(format!("{}_window", kind.usual()))),
            ("bar", json!(self.bar)),
            (
                "ratio",
                json!((self.usual > 0.0).then(|| tenths(self.ratio()))),
            ),
            ("peak_at", json!(stamp(self.peak_at))),
            ("ongoing", json!(self.ongoing)),
        ])
        .map(|(key, value)| (key.to_string(), value))
        .collect()
    }

    fn ratio(&self) -> f64 {
        self.events as f64 / self.usual
    }

    fn summary(&self, bucket: Bucket) -> String {
        let usual = match self.usual > 0.0 {
            true => format!(
                "{:.1}× its {} {} min of the previous 24 h",
                self.ratio(),
                self.subject.kind().usual(),
                bucket.minutes()
            ),
            false => "none in the previous 24 h".to_string(),
        };
        format!(
            "{}: {}, {}, {usual}",
            verbs(self.outcome, [self]),
            self.subject.spoken(),
            self.burst(bucket),
        )
    }

    fn burst(&self, bucket: Bucket) -> String {
        format!(
            "{} requests in {} min at {} UTC",
            grouped(self.events),
            bucket.minutes(),
            self.peak_at.format("%H:%M")
        )
    }
}

impl Reported {
    fn json(&self, bucket: Bucket) -> Value {
        match self {
            Self::One(finding) => Value::Object(
                finding
                    .fields()
                    .into_iter()
                    .chain([("summary".to_string(), json!(finding.summary(bucket)))])
                    .collect(),
            ),
            Self::Many(group) => {
                let busiest = &group[0];
                let kind = busiest.subject.kind();
                json!({
                    "id": format!("{}:{}:many", kind.name(), busiest.outcome.name()),
                    "kind": kind.name(),
                    "outcome": busiest.outcome.name(),
                    "count": group.len(),
                    "events": busiest.events,
                    "peak_at": stamp(busiest.peak_at),
                    "ongoing": group.iter().any(|finding| finding.ongoing),
                    "summary": format!(
                        "{}: {} {} over the bar; busiest {} with {}",
                        verbs(busiest.outcome, group),
                        group.len(),
                        kind.plural(),
                        busiest.subject.spoken(),
                        busiest.burst(bucket),
                    ),
                    "top": group.iter().take(MAX_PER_KIND).map(Finding::fields).collect::<Vec<_>>(),
                })
            }
        }
    }
}

fn verbs<'a>(outcome: Outcome, found: impl IntoIterator<Item = &'a Finding>) -> String {
    found
        .into_iter()
        .flat_map(|finding| finding.actions.keys())
        .map(|action| outcome.verb(action))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(" / ")
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    digits
        .char_indices()
        .fold(String::new(), |mut out, (at, digit)| {
            if at > 0 && (digits.len() - at).is_multiple_of(3) {
                out.push(',');
            }
            out.push(digit);
            out
        })
}

fn tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn report(ask: &Ask, zone: &Resolved, dataset: &Dataset, by_kind: &BTreeMap<Kind, Rows>) -> Value {
    let window = &ask.window;
    let found = by_kind
        .iter()
        .flat_map(|(&kind, rows)| findings(kind, dataset, rows, window, ask.sensitivity))
        .collect();
    let findings: Vec<Value> = collapsed(explained(found))
        .iter()
        .map(|reported| reported.json(window.bucket))
        .collect();
    let events = by_kind
        .get(&Kind::Action)
        .into_iter()
        .flat_map(|rows| held(Kind::Action, dataset, rows, window))
        .filter(|keyed| keyed.at == Some(window.from))
        .fold(BTreeMap::<Outcome, u64>::new(), |mut events, keyed| {
            *events.entry(keyed.outcome).or_default() += keyed.count;
            events
        });
    let counted = |outcome| events.get(&outcome).copied().unwrap_or(0);
    let optional = [
        ("zone_name", zone.name.as_deref()),
        ("coverage", dataset.coverage),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, json!(value))));
    Value::Object(
        [
            ("zone", json!(zone.tag)),
            ("dataset", json!(dataset.node)),
            ("sensitivity", json!(ask.sensitivity.name())),
            (
                "window",
                json!({ "from": stamp(window.from), "to": stamp(window.to), "minutes": window.bucket.minutes() }),
            ),
            ("held_from", json!(stamp(window.held_from))),
            (
                "baseline",
                json!({ "from": stamp(window.base_from), "to": stamp(window.held_from) }),
            ),
            ("poll_every_secs", json!(window.bucket.minutes() * 60)),
            (
                "events",
                json!({ "passed": counted(Outcome::Passed), "mitigated": counted(Outcome::Mitigated) }),
            ),
            (
                "truncated",
                json!(by_kind.values().any(|rows| rows.held.len() >= LIMIT)),
            ),
            ("findings", json!(findings)),
        ]
        .into_iter()
        .chain(optional)
        .map(|(key, value)| (key.to_string(), value))
        .collect(),
    )
}

#[cfg(test)]
mod tests;
