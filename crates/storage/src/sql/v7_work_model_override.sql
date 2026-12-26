-- Keep the selection with the Work even if its provider is later removed.
-- NULL for both identifiers preserves role-based routing for existing Works.
ALTER TABLE works ADD COLUMN model_override_provider_id TEXT;
ALTER TABLE works ADD COLUMN model_override_model_id TEXT
    CHECK (
        (model_override_provider_id IS NULL AND model_override_model_id IS NULL)
        OR (model_override_provider_id IS NOT NULL AND model_override_model_id IS NOT NULL
            AND length(trim(model_override_provider_id)) > 0
            AND length(trim(model_override_model_id)) > 0)
    );
