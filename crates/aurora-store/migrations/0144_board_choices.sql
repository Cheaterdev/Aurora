-- How a person wants the board of any project drawn.
--
--   `board_view`  `detailed` lists the ideas above the columns, `compact` draws
--                 each idea as a card in its column.
--   `task_cards`  1 shows every task of an idea as a card of its own as well.
ALTER TABLE user_preference ADD COLUMN board_view TEXT NOT NULL DEFAULT 'detailed'
    CHECK (board_view IN ('detailed', 'compact'));
ALTER TABLE user_preference ADD COLUMN task_cards INTEGER NOT NULL DEFAULT 0
    CHECK (task_cards IN (0, 1));
