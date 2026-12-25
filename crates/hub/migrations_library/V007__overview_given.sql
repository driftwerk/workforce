ALTER TABLE dashboards_started ADD COLUMN given boolean NOT NULL DEFAULT false;

ALTER TABLE dashboards ADD COLUMN given boolean NOT NULL DEFAULT false;

WITH first AS (
    SELECT d.id, d.owner,
           lower(d.name) = 'overview' AS named,
           EXISTS (
               SELECT 1 FROM jsonb_array_elements(d.layout) area
               WHERE area->>'id' IN
                   ('sessions', 'needs', 'plans', 'pipelines', 'agenda', 'timeline', 'activity')
           ) AS keyed
    FROM dashboards d
    JOIN dashboards_started s ON s.owner = d.owner AND d.created_at = s.at
), overviews AS (
    UPDATE dashboards d SET given = true
    FROM first f
    WHERE d.id = f.id AND f.named AND f.keyed
)
UPDATE dashboards_started s SET given = NOT EXISTS (
    SELECT 1 FROM first f WHERE f.owner = s.owner AND NOT f.named AND NOT f.keyed
);
