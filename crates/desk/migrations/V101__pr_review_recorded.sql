-- When Desk recorded each review session's verdict and told its plan of
-- it (DW-745): once a review, a hub restart behind it. It goes with its
-- link. Additive.
ALTER TABLE pr_review_sessions ADD COLUMN IF NOT EXISTS recorded_at TIMESTAMPTZ;
