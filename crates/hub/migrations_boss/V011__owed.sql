-- What the hub owes a conversation's person once (DW-871): `what` names it.
-- Each conversation made before this release, and not set aside, is owed
-- `updates:v1`, the one line saying its boss now follows their update
-- settings; one made after never is. Paying a debt deletes its row in the
-- same step as recording its notice, so it is said once however many
-- replicas sweep.
CREATE TABLE IF NOT EXISTS owed (
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    what         TEXT NOT NULL,
    PRIMARY KEY (conversation, what)
);

INSERT INTO owed (conversation, what)
SELECT id, 'updates:v1' FROM conversations WHERE strpos(scope, '#left-') = 0
ON CONFLICT DO NOTHING;
