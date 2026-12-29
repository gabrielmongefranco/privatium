-- This file is part of Privatium
-- apps/_lint/pass/PV112/pv112ok/schema.sql
-- Author(s): Gabriel Mongefranco
-- Created: 2026-12-28
-- Last Modified: 2026-12-28
-- Summary: PV112 pass: no column declares a DEFAULT; the handler that writes a task sets its
--          status itself.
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
    status VARCHAR NOT NULL CHECK (status IN ('open', 'done'))
);
