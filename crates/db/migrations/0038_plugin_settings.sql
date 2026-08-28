-- Plugin settings storage (M4). Non-secret values for external plugins.
-- Secrets live in the OS keyring or a 0600 file beside the DB — never here.
--
-- PRIMARY KEY (plugin_id, key) allows O(1) keyed reads and full-plugin scans.
-- value is stored as TEXT; the daemon validates type/range at write time.
CREATE TABLE plugin_settings (
    plugin_id TEXT NOT NULL,
    key       TEXT NOT NULL,
    value     TEXT NOT NULL,
    PRIMARY KEY (plugin_id, key)
);
