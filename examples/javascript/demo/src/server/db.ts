import { SQL } from "bun";
type Row = Record<string, unknown>;
import { tako } from "tako.sh";

import type {
  BaseSnapshot,
  DbBase,
  DbSupplyRequest,
  MissionLogEvent,
  Step,
  StepState,
} from "./types";
import { EMPTY_RETRIES, EMPTY_STEPS } from "./types";

const l = tako.logger.child("db");
export const RECORD_RETENTION_MS = 3 * 24 * 60 * 60 * 1000;

let connection: Promise<SQL> | undefined;

/**
 * The `mission` database bound in tako.toml. Tako serves it next to the app,
 * through a private PostgreSQL endpoint in development and production, and
 * applies `migrations/` to it before the app starts.
 */
function db(): Promise<SQL> {
  connection ??= Promise.resolve(new SQL(missionDatabase().url));
  return connection;
}

function missionDatabase() {
  const database = tako.db.mission;
  if (!database) {
    throw new Error(
      'No database is bound as `mission`. Create one with `tako db create mission` and bind it with `db = { mission = "mission" }` under [envs.<env>] in tako.toml.',
    );
  }
  return database;
}

/** Uses `client` instead of the bound database. For tests. */
export function useClient(client: SQL): Promise<SQL> {
  connection = Promise.resolve(client);
  return connection;
}

export async function ensureBase(slug: string): Promise<DbBase> {
  const client = await db();
  const [row] = await client`INSERT INTO bases (slug,created_at) VALUES (${slug},${Date.now()})
    ON CONFLICT (slug) DO UPDATE SET slug=excluded.slug RETURNING slug,created_at`;
  if (!row) {
    throw new Error(`Failed to upsert base '${slug}'`);
  }
  return { slug: String(row["slug"]), createdAt: Number(row["created_at"]) };
}

export async function createRequest(input: {
  requestId: string;
  baseSlug: string;
  item: string;
}): Promise<DbSupplyRequest> {
  const now = Date.now();
  const steps = { ...EMPTY_STEPS };
  const retries = { ...EMPTY_RETRIES };
  const client = await db();
  await client`INSERT INTO supply_requests (request_id,base_slug,item,is_complete,steps_json,retries_json,created_at,updated_at)
    VALUES (${input.requestId},${input.baseSlug},${input.item},false,${JSON.stringify(steps)},${JSON.stringify(retries)},${now},${now})`;
  return {
    requestId: input.requestId,
    baseSlug: input.baseSlug,
    item: input.item,
    isComplete: false,
    steps,
    retries,
    createdAt: now,
    updatedAt: now,
  };
}

export async function applyMissionEventToRequest(
  event: MissionLogEvent,
): Promise<DbSupplyRequest | null> {
  const client = await db();
  // Read, apply, and write in one transaction so concurrent events for a
  // request cannot overwrite each other's steps.
  return client.begin(async (tx) => {
    const [req] =
      await tx`SELECT is_complete,steps_json,retries_json FROM supply_requests WHERE request_id=${event.requestId} FOR UPDATE`;
    if (!req) {
      l.warn("dropping orphan event for unknown request", {
        requestId: event.requestId,
        step: event.step ?? null,
        status: event.status ?? null,
      });
      return null;
    }

    const next = applyEvent(
      Number(req["is_complete"]) !== 0,
      JSON.parse(String(req["steps_json"])) as Record<Step, StepState>,
      JSON.parse(String(req["retries_json"])) as Record<Step, number>,
      event,
    );

    const [row] = await tx`UPDATE supply_requests SET is_complete=${next.isComplete},
        steps_json=${JSON.stringify(next.steps)}, retries_json=${JSON.stringify(next.retries)}, updated_at=${event.timestamp}
        WHERE request_id=${event.requestId} RETURNING *`;
    return row ? mapRequestRow(row) : null;
  });
}

function applyEvent(
  isComplete: boolean,
  steps: Record<Step, StepState>,
  retries: Record<Step, number>,
  event: MissionLogEvent,
): {
  isComplete: boolean;
  steps: Record<Step, StepState>;
  retries: Record<Step, number>;
} {
  if (!event.step || !event.status) return { isComplete, steps, retries };

  if (event.step === "complete") {
    return { isComplete: true, steps, retries };
  }

  if (event.step in steps) {
    const stepKey = event.step as Step;
    if (event.status === "failed") {
      return {
        isComplete,
        steps: { ...steps, [stepKey]: "failed" },
        retries: { ...retries, [stepKey]: retries[stepKey] + 1 },
      };
    }
    return { isComplete, steps: { ...steps, [stepKey]: event.status }, retries };
  }

  return { isComplete, steps, retries };
}

export async function getBaseSnapshot(slug: string): Promise<BaseSnapshot> {
  const base = await ensureBase(slug);
  const client = await db();
  const requests =
    await client`SELECT * FROM supply_requests WHERE base_slug=${slug} ORDER BY created_at DESC LIMIT 50`;
  return { base, requests: requests.map(mapRequestRow) };
}

export async function cleanupOldRecords(now = Date.now()): Promise<{
  cutoff: number;
  requestsDeleted: number;
  basesDeleted: number;
}> {
  const cutoff = now - RECORD_RETENTION_MS;
  const client = await db();
  return client.begin(async (tx) => {
    const requests = await tx`DELETE FROM supply_requests WHERE created_at < ${cutoff}`;
    const bases = await tx`DELETE FROM bases WHERE created_at < ${cutoff}
        AND NOT EXISTS(SELECT 1 FROM supply_requests WHERE supply_requests.base_slug=bases.slug)`;
    return { cutoff, requestsDeleted: requests.count, basesDeleted: bases.count };
  });
}

function mapRequestRow(row: Row): DbSupplyRequest {
  return {
    requestId: String(row["request_id"]),
    baseSlug: String(row["base_slug"]),
    item: String(row["item"]),
    isComplete: Number(row["is_complete"]) !== 0,
    steps: JSON.parse(String(row["steps_json"])) as Record<Step, StepState>,
    retries: JSON.parse(String(row["retries_json"])) as Record<Step, number>,
    createdAt: Number(row["created_at"]),
    updatedAt: Number(row["updated_at"]),
  };
}
