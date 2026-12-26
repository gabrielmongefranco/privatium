-- This file is part of Privatium
-- apps/animals/lib/tree.lua
-- Author(s): Gabriel Mongefranco
-- Created: 2026-08-28
-- Last Modified: 2026-12-26
-- Summary: Queries over the decision tree. Kept out of app.lua so the routes stay readable — the same
--          split any growing app should make.
-- Notes: See README file for documentation and full license information.
--
-- Copyright © 2026 Gabriel Mongefranco
--
-- This program is free software: you can redistribute it and/or modify
-- it under the terms of the GNU General Public License as published by
-- the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
--
-- This program is distributed in the hope that it will be useful,
-- but WITHOUT ANY WARRANTY; without even the implied warranty of
-- MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
-- GNU General Public License for more details.
--
-- You should have received a copy of the GNU General Public License along
-- with this program. If not, see <https://www.gnu.org/licenses/>.

local pv = require 'privatium'
local M  = {}

-- Trim and reject empty input. Returns nil when there is nothing usable.
function M.clean(s)
  s = (s or ''):gsub('^%s+', ''):gsub('%s+$', '')
  return s ~= '' and s or nil
end

-- The tree every fresh game starts from: one question and one animal on each side. Small on
-- purpose, so the first round already teaches something, and the first wrong guess grows it.
M.STARTER = {
  question = 'Does it have legs?',
  yes      = 'dog',
  no       = 'fish',
}

-- The starter question as a row, for the board to show while no tree is stored, so that
-- opening the game writes nothing. It has no id because it is never stored: the first
-- answer stores the real tree before it moves the round.
function M.starter_root()
  return { kind = 'q', text = M.STARTER.question }
end

-- Write the starter tree through `tx`, inside a batch the caller owns. The leaves are
-- appended first because the question references their minted ids; nothing points at the
-- question, which is what makes it the root.
function M.plant(tx)
  local yes = tx.append('node', { kind = 'a', text = M.STARTER.yes })
  local no  = tx.append('node', { kind = 'a', text = M.STARTER.no })
  tx.append('node', { kind = 'q', text = M.STARTER.question, yes_id = yes, no_id = no })
end

-- The root is a node nobody points at. Two computers that each stored a tree before they
-- were paired hold two roots after they sync, and a teach that crossed a Forget
-- everything can leave animals nobody points at. Every computer picks the same one: a
-- question before an animal, then the lowest id. Minted ids sort by the time they were
-- written, so of two stored trees the older wins; the example records' fixed ids sort
-- before any minted one.
function M.root_id()
  local r = pv.query1([[
    SELECT n.id FROM node n
    WHERE NOT EXISTS (SELECT 1 FROM node p WHERE p.yes_id = n.id OR p.no_id = n.id)
    ORDER BY n.kind = 'q' DESC, n.id
    LIMIT 1
  ]])
  return r and r.id
end

-- Every animal with the questions that lead to it. While no tree is stored, the starter's
-- two animals, so this page agrees with the board.
--
-- `id` is selected as well as `text` because views/knowledge.lsp needs a stable,
-- unique value for the `aria-controls` / `id` pair on each collapsible path. Two
-- animals can share a name in a tree that has been reset and rebuilt; ULIDs
-- cannot, so the accessible name never points at the wrong element.
function M.knowledge()
  local rows = pv.query([[
    WITH RECURSIVE walk(id, depth, path) AS (
      SELECT n.id, 0, ''
      FROM node n
      WHERE NOT EXISTS (SELECT 1 FROM node p WHERE p.yes_id = n.id OR p.no_id = n.id)

      UNION ALL

      SELECT c.id,
             w.depth + 1,
             w.path || CASE WHEN w.path = '' THEN '' ELSE ' -> ' END
                    || p.text || ': ' || t.answer
      FROM walk w
      JOIN node p ON p.id = w.id AND p.kind = 'q'
      CROSS JOIN (SELECT 'yes' AS answer UNION ALL SELECT 'no') AS t
      JOIN node c ON c.id = CASE WHEN t.answer = 'yes' THEN p.yes_id ELSE p.no_id END
    )
    SELECT w.depth, w.path, n.id AS animal_id, n.text AS animal
    FROM walk w JOIN node n ON n.id = w.id
    WHERE n.kind = 'a'
    ORDER BY w.depth, n.text
  ]])
  if #rows > 0 then return rows end
  return {
    { depth = 1, path = M.STARTER.question .. ': yes', animal_id = 'starter-yes', animal = M.STARTER.yes },
    { depth = 1, path = M.STARTER.question .. ': no',  animal_id = 'starter-no',  animal = M.STARTER.no },
  }
end

-- The questions the tree learned most recently, newest first, at most `limit` of them.
-- Every teach adds exactly one question, and its two answers are leaves minted in that
-- same batch; a leaf keeps its id when it later becomes a question itself. So the larger
-- of a question's two answer ids is when the question was learned, on whichever device
-- taught it, because minted ids sort by the time they were written. While no tree is
-- stored, the starter question, so this list agrees with the board.
function M.recent(limit)
  local rows = pv.query([[
    SELECT id, text FROM node
    WHERE kind = 'q'
    ORDER BY max(yes_id, no_id) DESC, id DESC
    LIMIT ?
  ]], { limit })
  if #rows > 0 then return rows end
  return { { id = 'starter', text = M.STARTER.question } }
end

-- How many animals and questions the tree holds. While no tree is stored, the starter's
-- counts, since that is the tree the board shows.
function M.stats()
  local counts = pv.query1([[
    SELECT count(*) FILTER (WHERE kind = 'a') AS animals,
           count(*) FILTER (WHERE kind = 'q') AS questions
    FROM node
  ]])
  if counts.animals + counts.questions > 0 then return counts end
  return { animals = 2, questions = 1 }
end

return M
