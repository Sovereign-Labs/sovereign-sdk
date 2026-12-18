-- Heartbeats update both tables frequently. Only notify discovery of routing
-- changes.
CREATE OR REPLACE TRIGGER leader_changes_trigger
    AFTER INSERT ON sequencer_leader
    FOR EACH ROW
    EXECUTE FUNCTION notify_leader_changes();

CREATE TRIGGER leader_changes_update_trigger
    AFTER UPDATE ON sequencer_leader
    FOR EACH ROW WHEN (OLD.node_id IS DISTINCT FROM NEW.node_id)
    EXECUTE FUNCTION notify_leader_changes();

CREATE OR REPLACE TRIGGER nodes_changes_trigger
    AFTER INSERT OR DELETE ON nodes
    FOR EACH ROW
    EXECUTE FUNCTION notify_nodes_changes();

CREATE TRIGGER nodes_changes_update_trigger
    AFTER UPDATE ON nodes
    FOR EACH ROW WHEN (OLD.address IS DISTINCT FROM NEW.address)
    EXECUTE FUNCTION notify_nodes_changes();

-- Allow heartbeat-only updates to use PostgreSQL's heap-only tuple optimization.
DROP INDEX IF EXISTS idx_nodes_last_updated;
