-- 30-day grace period before an account is erased (ADR-0020). Deleting in the app disables the
-- account at once (Kratos identity inactive, sessions revoked) and schedules the erasure; until
-- then support can restore it. `deleted_at` keeps its meaning: the erasure has started
-- (`user.deleted` queued, the services purge their data).

ALTER TABLE users
    ADD COLUMN deletion_requested_at timestamptz,  -- the user asked to delete the account
    ADD COLUMN erase_after           timestamptz,  -- end of the grace period
    ADD COLUMN kratos_disabled_at    timestamptz;  -- identity set inactive, sessions revoked

-- Grace periods that have ended (the catch-up loop erases these)
CREATE INDEX users_erase_due_idx ON users (erase_after)
    WHERE erase_after IS NOT NULL AND deleted_at IS NULL;
