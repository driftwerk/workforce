-- Every copy of one thing the person's Desks sent an agent, whichever Desk
-- sent it: a read takes only the newest (DW-940).
CREATE INDEX items_copies ON items (person, agent, kind, ref);
