CREATE TABLE caldav_items (
    calendar uuid NOT NULL REFERENCES calendars (id) ON DELETE CASCADE,
    href text NOT NULL,
    etag text NOT NULL,
    uid text NOT NULL,
    PRIMARY KEY (calendar, href)
);
