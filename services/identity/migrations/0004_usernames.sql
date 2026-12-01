-- Usernames (aret-backend, ADR-0021). Kratos holds each account's current username and keeps it
-- unique; this history adds the two rules Kratos can't: a user changes it at most once every 30
-- days, and a released name (renamed or erased account) stays reserved 30 days for nobody else.

CREATE TABLE usernames (
    name         text        NOT NULL,
    user_id      uuid        NOT NULL,
    claimed_at   timestamptz NOT NULL DEFAULT now(),
    released_at  timestamptz,               -- renamed away, or the account was erased
    PRIMARY KEY (name, claimed_at)
);

-- Each account has at most one current name
CREATE UNIQUE INDEX usernames_current_idx ON usernames (user_id) WHERE released_at IS NULL;
-- Recently released names, looked up on every check
CREATE INDEX usernames_released_idx ON usernames (name, released_at) WHERE released_at IS NOT NULL;
