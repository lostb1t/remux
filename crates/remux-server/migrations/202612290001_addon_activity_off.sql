-- `player` and `library` tell an addon what users watch. An addon that lists
-- them in its manifest got them saved as enabled while they did nothing, so
-- turn them off: sending activity is for the admin to switch on.
UPDATE addons
SET resources = (
    SELECT json_group_array(r.value)
    FROM json_each(addons.resources) r
    WHERE r.value NOT IN ('player', 'library')
)
WHERE EXISTS (
    SELECT 1
    FROM json_each(addons.resources) r
    WHERE r.value IN ('player', 'library')
);
