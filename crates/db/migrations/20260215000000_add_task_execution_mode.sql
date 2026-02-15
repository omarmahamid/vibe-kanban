ALTER TABLE tasks
ADD COLUMN execution_mode TEXT NOT NULL DEFAULT 'standard'
CHECK (execution_mode IN ('standard', 'bug_analyzer'));
