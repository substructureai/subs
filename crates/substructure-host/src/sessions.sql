WITH sessions AS (
    SELECT
        session,
        owner,
        (
            SELECT event ->> '$.at' FROM events
            WHERE events.session = owners.session
            ORDER BY position DESC LIMIT 1
        ) AS at,
        CASE
            WHEN EXISTS (SELECT 1 FROM calls WHERE calls.session = owners.session AND open)
                THEN 'running'
            ELSE (
                SELECT event ->> '$.outcome' FROM events
                WHERE events.session = owners.session
                AND event ->> '$.type' = 'call.closed'
                AND event ->> '$.call.kind' = 'branch'
                AND event ->> '$.call.maker' IS NULL
                ORDER BY position DESC LIMIT 1
            )
        END AS status
    FROM owners
    WHERE tenant = ?1 AND (?2 IS NULL OR owner = ?2)
)
SELECT session, owner, at, status FROM sessions
WHERE at IS NOT NULL AND (?3 IS NULL OR status = ?3)
ORDER BY at DESC, session
LIMIT ?4
