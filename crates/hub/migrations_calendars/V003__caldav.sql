CREATE TABLE caldav_items (
    calendar uuid NOT NULL REFERENCES calendars (id) ON DELETE CASCADE,
    href text NOT NULL,
    etag text NOT NULL,
    uid text NOT NULL,
    unknown text[] NOT NULL DEFAULT '{}',
    PRIMARY KEY (calendar, href)
);
