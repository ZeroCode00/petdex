-- ?1 and ?2 are UTC timestamps. ?3 and ?4 are the same dates at nominal UTC
-- midnight, used to build ISO dates without SQLite's optional localtime extension.
WITH source_rows AS (
    SELECT l.app_type, l.model, l.input_tokens, l.output_tokens, l.cache_read_tokens,
           l.cache_creation_tokens, l.input_token_semantics, 1 AS requests
    FROM proxy_request_logs l
    WHERE l.app_type IN ('codex', 'agy', 'dsh', 'zcode')
      AND l.created_at >= ?1 AND l.created_at < ?2
      -- A Codex session may also have been counted by the proxy.
      AND NOT (
          l.app_type = 'codex' AND COALESCE(l.data_source, 'proxy') = 'codex_session'
          AND EXISTS (
              SELECT 1 FROM proxy_request_logs p
              WHERE p.app_type = l.app_type AND COALESCE(p.data_source, 'proxy') = 'proxy'
                AND p.status_code BETWEEN 200 AND 299
                AND p.created_at BETWEEN l.created_at - 600 AND l.created_at + 600
                AND p.input_tokens = l.input_tokens AND p.output_tokens = l.output_tokens
                AND p.cache_read_tokens = l.cache_read_tokens
                AND (
                    p.cache_creation_tokens = l.cache_creation_tokens
                    OR l.cache_creation_tokens = 0
                    OR (p.cache_creation_tokens = 0 AND l.input_token_semantics = 0)
                )
                -- Compare the final segment of names that include a provider prefix.
                AND (
                    (
                        NULLIF(LOWER(REPLACE(TRIM(l.model), RTRIM(TRIM(l.model), REPLACE(TRIM(l.model), '/', '')), '')), '') IS NOT NULL
                        AND LOWER(REPLACE(TRIM(p.model), RTRIM(TRIM(p.model), REPLACE(TRIM(p.model), '/', '')), ''))
                            = LOWER(REPLACE(TRIM(l.model), RTRIM(TRIM(l.model), REPLACE(TRIM(l.model), '/', '')), ''))
                    )
                    OR LOWER(TRIM(l.model)) = 'unknown' OR LOWER(TRIM(p.model)) = 'unknown'
                    OR (
                        LOWER(REPLACE(TRIM(p.request_model), RTRIM(TRIM(p.request_model), REPLACE(TRIM(p.request_model), '/', '')), '')) NOT IN ('', 'unknown')
                        AND LOWER(REPLACE(TRIM(p.request_model), RTRIM(TRIM(p.request_model), REPLACE(TRIM(p.request_model), '/', '')), ''))
                            = LOWER(REPLACE(TRIM(l.model), RTRIM(TRIM(l.model), REPLACE(TRIM(l.model), '/', '')), ''))
                    )
                )
          )
      )
    UNION ALL
    SELECT app_type, model, input_tokens, output_tokens, cache_read_tokens,
           cache_creation_tokens, input_token_semantics, request_count
    FROM usage_daily_rollups
    WHERE app_type IN ('codex', 'agy', 'dsh', 'zcode')
      AND date >= date(?3, 'unixepoch') AND date < date(?4, 'unixepoch')
)
SELECT app_type, COALESCE(NULLIF(TRIM(model), ''), 'unknown') AS recorded_model,
       COALESCE(SUM(requests), 0) AS requests,
       COALESCE(SUM(CASE
           WHEN app_type IN ('codex', 'agy') AND input_token_semantics = 1
                AND input_tokens >= cache_read_tokens + cache_creation_tokens
             THEN input_tokens - cache_read_tokens - cache_creation_tokens
           WHEN app_type IN ('codex', 'agy') AND input_token_semantics = 0
                AND input_tokens >= cache_read_tokens
             THEN input_tokens - cache_read_tokens
           ELSE input_tokens
       END), 0) AS new_input,
       COALESCE(SUM(output_tokens), 0) AS output,
       COALESCE(SUM(cache_read_tokens), 0) AS cache_read,
       COALESCE(SUM(cache_creation_tokens), 0) AS cache_write
FROM source_rows
GROUP BY app_type, recorded_model;
