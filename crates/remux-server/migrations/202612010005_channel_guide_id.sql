-- An admin-set XMLTV channel id for a Live TV channel. The IPTV import never
-- writes it, so it survives every refresh, and the guide import uses it
-- instead of the provider's tvg_id.
ALTER TABLE media ADD COLUMN guide_id TEXT;
