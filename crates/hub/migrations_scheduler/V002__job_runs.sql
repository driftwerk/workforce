-- The runs of each scheduled job, so every hub instance and every restart
-- sees the same history. `id` is the order runs were kept in. A run goes
-- with its job: its output is the job's owner's.
CREATE TABLE job_runs (
    agent_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    id BIGINT GENERATED ALWAYS AS IDENTITY,
    job_name TEXT NOT NULL,
    started_at TIMESTAMPTZ NOT NULL,
    finished_at TIMESTAMPTZ NOT NULL,
    duration_ms BIGINT NOT NULL,
    success BOOLEAN NOT NULL,
    output TEXT NOT NULL,
    delivered BOOLEAN NOT NULL,
    note TEXT,
    PRIMARY KEY (agent_id, job_id, id),
    FOREIGN KEY (agent_id, job_id) REFERENCES jobs (agent_id, id) ON DELETE CASCADE
);

-- An agent's latest runs across all its jobs.
CREATE INDEX job_runs_by_agent ON job_runs (agent_id, id);
