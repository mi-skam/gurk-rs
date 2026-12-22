-- A replaced chat may not reappear until the next contact sync or message.
CREATE TABLE pending_mutes (id BLOB PRIMARY KEY NOT NULL);
CREATE TRIGGER restore_mute AFTER INSERT ON channels
WHEN EXISTS (SELECT 1 FROM pending_mutes WHERE id = NEW.id)
BEGIN
    UPDATE channels SET muted = TRUE WHERE id = NEW.id;
    DELETE FROM pending_mutes WHERE id = NEW.id;
END;
