-- Add interruption markers to cancelled dialogue rounds written by older versions.
INSERT INTO history (session_id, round_id, payload)
SELECT session_id, id, '{"round_interrupted":"cancelled"}'
FROM rounds
WHERE status = 'cancelled'
  AND CASE WHEN json_valid(request) THEN json_type(request, '$.input') = 'text' ELSE 0 END;

PRAGMA user_version = 4;
