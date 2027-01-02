-- Deleting media did nothing with this permission until now and was stored as
-- off. Admins could always delete, so they keep that until one turns it off.
UPDATE users
SET policy = json_set(policy, '$.EnableContentDeletion', json('true'))
WHERE policy IS NOT NULL
  AND is_admin = 1;
