-- What the plan guard knows, kept so every hub replica knows the same: each
-- plan's windows as last read, by the key the guard reads them under (a
-- login, or the plan's account), and when the person last let a unit of
-- background work go on after it was stopped as a runaway. A newer reading
-- or resume replaces an older one, never the other way round. Additive: new
-- tables only.
CREATE TABLE IF NOT EXISTS plan_readings (
    key TEXT PRIMARY KEY,
    plan TEXT NOT NULL,
    windows JSONB NOT NULL,
    observed_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS work_resumes (
    work TEXT PRIMARY KEY,
    resumed_at TIMESTAMPTZ NOT NULL
);
