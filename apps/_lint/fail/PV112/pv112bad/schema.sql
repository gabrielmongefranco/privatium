-- This file is part of Privatium
-- apps/_lint/fail/PV112/pv112bad/schema.sql
-- Author(s): Gabriel Mongefranco
-- Created: 2026-12-28
-- Last Modified: 2026-12-28
-- Summary: PV112 fail: status declares DEFAULT 'open', which no write applies. An event that
--          leaves the key out is stored with NULL, and NOT NULL refuses it.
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

CREATE TABLE task (
    id     VARCHAR PRIMARY KEY,
    title  VARCHAR NOT NULL,
    status VARCHAR NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done'))
);
