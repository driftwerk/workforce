ALTER TABLE dashboards_started ADD COLUMN given boolean NOT NULL DEFAULT false;

UPDATE dashboards_started s SET given = NOT EXISTS (
    SELECT 1 FROM dashboards d
    WHERE d.owner = s.owner
      AND d.created_at <= s.at
      AND lower(d.name) <> 'overview'
      AND NOT EXISTS (
          SELECT 1 FROM placements p
          JOIN (VALUES
              ('sessions', 'd980b11e-0000-4000-8000-000000000101'::uuid),
              ('needs', 'd980b11e-0000-4000-8000-000000000102'::uuid),
              ('plans', 'd980b11e-0000-4000-8000-000000000103'::uuid),
              ('pipelines', 'd980b11e-0000-4000-8000-000000000104'::uuid),
              ('agenda', 'd980b11e-0000-4000-8000-000000000105'::uuid),
              ('timeline', 'd980b11e-0000-4000-8000-000000000106'::uuid),
              ('activity', 'd980b11e-0000-4000-8000-000000000107'::uuid)
          ) AS built_in (area, item) ON p.area = built_in.area AND p.item = built_in.item
          WHERE p.dashboard = d.id
      )
);
