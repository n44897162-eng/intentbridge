/**
 * IntentBridge local management service.
 *
 * Loopback only, one-time session token, strict CSP, no external network calls.
 * All flow semantics come from the Rust engine; this server stores, validates
 * and orchestrates but never "simulates success".
 */
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import { randomUUID } from 'node:crypto';
import { createReadStream, existsSync, realpathSync, statSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { dirname, extname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { collectSecretRefs, timingSafeEqualString, redact } from '@intentbridge/protocol';
import {
  canonicalJson,
  hashJson,
  loadFlow,
  validateFlow,
  validateFlowForExecution,
  type Flow,
  type ValidationResult,
} from '@intentbridge/action-ir';
import { buildFlowFromRecording, type Recording } from '@intentbridge/web-core';
import { assertLoopback, createSessionToken } from '@intentbridge/protocol';
import { AppDatabase } from './db.js';
import { isPathInside } from './paths.js';
import { LocalSecretStore } from './secrets.js';
import { coerceFlowVariables } from './variables.js';
import { RunManager, defaultSettings, type ShellSettings } from './runs.js';
import { decryptFlowPackage, encryptFlowPackage, isEncryptedPackage } from './package.js';

const here = dirname(fileURLToPath(import.meta.url));

export interface AppOptions {
  dataDir?: string;
  port?: number;
  token?: string;
  host?: string;
  /** Static UI directory; defaults to the built shell. */
  uiDir?: string;
}

export interface AppInstance {
  server: Server;
  port: number;
  token: string;
  url: string;
  db: AppDatabase;
  secrets: LocalSecretStore;
  runs: RunManager;
  close: () => Promise<void>;
}

class HttpError extends Error {
  readonly status: number;
  readonly code: string;
  readonly detail?: unknown;

  constructor(status: number, code: string, message: string, detail?: unknown) {
    super(message);
    this.status = status;
    this.code = code;
    this.detail = detail;
  }
}

function json(res: ServerResponse, status: number, value: unknown): void {
  const body = JSON.stringify(value);
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-store',
    'x-content-type-options': 'nosniff',
  });
  res.end(body);
}

function text(
  res: ServerResponse,
  status: number,
  value: string,
  contentType = 'text/plain; charset=utf-8',
): void {
  res.writeHead(status, {
    'content-type': contentType,
    'cache-control': 'no-store',
    'x-content-type-options': 'nosniff',
  });
  res.end(value);
}

async function readBody(req: IncomingMessage, limit = 2 * 1024 * 1024): Promise<unknown> {
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of req) {
    size += (chunk as Buffer).length;
    if (size > limit) throw new HttpError(413, 'BODY_TOO_LARGE', 'request body is too large');
    chunks.push(chunk as Buffer);
  }
  if (chunks.length === 0) return {};
  const raw = Buffer.concat(chunks).toString('utf8');
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    throw new HttpError(400, 'INVALID_JSON', 'request body must be JSON');
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

async function readObjectBody(
  req: IncomingMessage,
  limit = 2 * 1024 * 1024,
): Promise<Record<string, unknown>> {
  const body = await readBody(req, limit);
  if (!isPlainObject(body)) {
    throw new HttpError(400, 'INVALID_BODY', 'request body must be a JSON object');
  }
  return body;
}

function sendFile(res: ServerResponse, filePath: string, headers: Record<string, string>): void {
  const stream = createReadStream(filePath);
  let started = false;
  stream.once('open', () => {
    started = true;
    res.writeHead(200, headers);
    stream.pipe(res);
  });
  stream.once('error', (error) => {
    if (!started && !res.headersSent) {
      json(res, 500, {
        error: {
          code: 'FILE_READ_FAILED',
          message: String((error as Error).message ?? error),
        },
      });
    } else {
      res.destroy();
    }
  });
  res.once('error', () => stream.destroy());
  res.once('close', () => stream.destroy());
}

function validateSettings(input: Record<string, unknown>): Record<string, unknown> {
  const output: Record<string, unknown> = {};
  if (input['evidence_retention_days'] !== undefined) {
    const value = Number(input['evidence_retention_days']);
    if (!Number.isInteger(value) || value < 0 || value > 365) {
      throw new HttpError(422, 'INVALID_SETTING', 'evidence_retention_days must be 0..365');
    }
    output['evidence_retention_days'] = value;
  }
  if (input['storage_limit_mb'] !== undefined) {
    const value = Number(input['storage_limit_mb']);
    if (!Number.isFinite(value) || value < 32 || value > 4096) {
      throw new HttpError(422, 'INVALID_SETTING', 'storage_limit_mb must be 32..4096');
    }
    output['storage_limit_mb'] = value;
  }
  if (input['headless'] !== undefined) output['headless'] = Boolean(input['headless']);
  if (input['log_level'] !== undefined) {
    if (!['debug', 'info', 'warn', 'error'].includes(String(input['log_level']))) {
      throw new HttpError(422, 'INVALID_SETTING', 'invalid log_level');
    }
    output['log_level'] = String(input['log_level']);
  }
  if (input['model_adapter_enabled'] !== undefined) {
    if (Boolean(input['model_adapter_enabled'])) {
      throw new HttpError(
        422,
        'MODEL_ADAPTER_DISABLED',
        'model adapters are not part of v1 and cannot be enabled',
      );
    }
    output['model_adapter_enabled'] = false;
  }
  return output;
}

function validationPayload(result: ValidationResult): unknown {
  return {
    ok: result.ok,
    errors: result.errors,
    warnings: result.warnings,
  };
}

export async function createApp(options: AppOptions = {}): Promise<AppInstance> {
  const dataDir = resolve(options.dataDir ?? process.env.IB_DATA_DIR ?? '.data');
  const host = options.host ?? '127.0.0.1';
  assertLoopback(host);
  const db = AppDatabase.open(dataDir);
  const secrets = new LocalSecretStore(dataDir, db);
  const runs = new RunManager({ db, secrets, dataDir });
  runs.cleanupEvidence();
  const token = options.token ?? createSessionToken();
  const uiDir = options.uiDir ?? resolve(here, '..', 'dist');

  const authorize = (req: IncomingMessage, url: URL): boolean => {
    const header = req.headers['x-ib-token'];
    const provided =
      (Array.isArray(header) ? header[0] : header) ?? url.searchParams.get('token') ?? '';
    return (
      typeof provided === 'string' && provided.length > 0 && timingSafeEqualString(provided, token)
    );
  };

  const rejectCrossSite = (req: IncomingMessage, port: number): void => {
    const origin = req.headers.origin;
    if (typeof origin === 'string' && origin.length > 0) {
      const allowed = new Set([`http://127.0.0.1:${port}`, `http://localhost:${port}`]);
      if (!allowed.has(origin))
        throw new HttpError(403, 'IPC_UNAUTHORIZED', 'cross-origin request rejected');
    }
    const site = req.headers['sec-fetch-site'];
    if (typeof site === 'string' && site === 'cross-site') {
      throw new HttpError(403, 'IPC_UNAUTHORIZED', 'cross-site request rejected');
    }
  };

  const currentFlow = (flowId: string) => {
    const record = db.getFlow(flowId);
    if (!record) throw new HttpError(404, 'FLOW_NOT_FOUND', 'flow not found');
    return record;
  };

  const importFlow = (document: unknown, passphrase?: string, forceNewId = false): Flow => {
    let flowDocument = document;
    if (isEncryptedPackage(flowDocument)) {
      if (!passphrase)
        throw new HttpError(422, 'PASSPHRASE_REQUIRED', 'encrypted package needs a passphrase');
      try {
        flowDocument = decryptFlowPackage(flowDocument, passphrase);
      } catch {
        throw new HttpError(422, 'DECRYPT_FAILED', 'package could not be decrypted');
      }
    }
    const loaded = loadFlow(flowDocument);
    if (!loaded.flow) {
      throw new HttpError(422, 'INVALID_IR', 'flow validation failed', {
        diagnostics: loaded.report.diagnostics,
        applied_migrations: loaded.report.applied,
      });
    }
    let flow = loaded.flow;
    const importedAt = new Date().toISOString();
    // The stored revision slot is always 1; the document must commit to the
    // same revision/hash or revision history becomes self-contradictory.
    flow = {
      ...flow,
      revision: 1,
      created_at: importedAt,
      updated_at: importedAt,
      ...(forceNewId ? { flow_id: randomUUID() } : {}),
    };
    const existing = db.getFlow(flow.flow_id);
    if (existing) throw new HttpError(409, 'FLOW_EXISTS', 'a flow with this id already exists');
    const hash = hashJson(flow);
    db.createFlow(flow, hash, flow.created_by);
    return flow;
  };

  const api = async (
    req: IncomingMessage,
    res: ServerResponse,
    url: URL,
    port: number,
  ): Promise<boolean> => {
    if (!url.pathname.startsWith('/api/')) return false;
    if (url.pathname === '/api/health') {
      json(res, 200, {
        ok: true,
        service: 'intentbridge-shell',
        version: '0.1.0',
        schema_version: 1,
        now: new Date().toISOString(),
      });
      return true;
    }
    rejectCrossSite(req, port);
    if (!authorize(req, url)) {
      throw new HttpError(401, 'IPC_UNAUTHORIZED', 'missing or invalid session token');
    }
    const method = req.method ?? 'GET';
    const segments = url.pathname.split('/').filter(Boolean);

    // ------------------------------------------------------------- flows
    if (segments[1] === 'flows' && segments.length === 2 && method === 'GET') {
      json(res, 200, { flows: db.listFlows() });
      return true;
    }
    if (segments[1] === 'flows' && segments[2] === 'import' && method === 'POST') {
      const body = await readObjectBody(req);
      if (!body.document) throw new HttpError(400, 'INVALID_BODY', 'document is required');
      const passphrase = typeof body.passphrase === 'string' ? body.passphrase : undefined;
      const flow = importFlow(body.document, passphrase, body.new_id === true);
      json(res, 201, { flow, revision: 1, hash: hashJson(flow) });
      return true;
    }
    if (segments[1] === 'flows' && segments.length === 2 && method === 'POST') {
      const body = await readObjectBody(req);
      if (!body.document) throw new HttpError(400, 'INVALID_BODY', 'document is required');
      const passphrase = typeof body.passphrase === 'string' ? body.passphrase : undefined;
      const flow = importFlow(body.document, passphrase, false);
      json(res, 201, { flow, revision: 1, hash: hashJson(flow) });
      return true;
    }
    if (segments[1] === 'flows' && segments.length === 3) {
      const flowId = segments[2] as string;
      if (method === 'GET') {
        const record = currentFlow(flowId);
        json(res, 200, {
          flow: record.flow,
          revision: record.revision,
          hash: record.hash,
          created_at: record.created_at,
          created_by: record.created_by,
          signature: record.signature,
          signature_status: record.signature ? 'signed' : 'unsigned',
        });
        return true;
      }
      if (method === 'PUT') {
        const body = await readObjectBody(req);
        if (!isPlainObject(body.flow)) throw new HttpError(400, 'INVALID_BODY', 'flow is required');
        const flow = body.flow as unknown as Flow;
        if (flow.flow_id !== flowId)
          throw new HttpError(409, 'FLOW_ID_MISMATCH', 'flow_id mismatch');
        const validation = validateFlow(flow);
        if (!validation.ok)
          throw new HttpError(
            422,
            'INVALID_IR',
            'flow validation failed',
            validationPayload(validation),
          );
        const createdBy = typeof body.created_by === 'string' ? body.created_by : 'shell';
        let saved: { revision: number; hash: string };
        try {
          saved = db.saveFlow(
            flow,
            createdBy,
            typeof body.base_revision === 'number' ? body.base_revision : undefined,
          );
        } catch (error) {
          if (String((error as Error).message).includes('REVISION_CONFLICT')) {
            throw new HttpError(409, 'REVISION_CONFLICT', 'the flow changed since it was loaded', {
              current_revision: db.getFlow(flow.flow_id)?.revision ?? null,
            });
          }
          throw error;
        }
        json(res, 200, {
          revision: saved.revision,
          hash: saved.hash,
          warnings: validation.warnings,
        });
        return true;
      }
      if (method === 'DELETE') {
        currentFlow(flowId);
        db.archiveFlow(flowId);
        json(res, 200, { archived: true });
        return true;
      }
    }
    if (segments[1] === 'flows' && segments[3] === 'revisions' && method === 'GET') {
      const flowId = segments[2] as string;
      if (segments.length === 5) {
        const revision = Number(segments[4]);
        const record = db.getRevision(flowId, revision);
        if (!record) throw new HttpError(404, 'REVISION_NOT_FOUND', 'revision not found');
        json(res, 200, record);
      } else {
        currentFlow(flowId);
        json(res, 200, { revisions: db.listRevisions(flowId) });
      }
      return true;
    }
    if (segments[1] === 'flows' && segments[3] === 'duplicate' && method === 'POST') {
      const record = currentFlow(segments[2] as string);
      const duplicate: Flow = {
        ...record.flow,
        flow_id: randomUUID(),
        name: `${record.flow.name} (副本)`,
        revision: 1,
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
      };
      db.createFlow(duplicate, hashJson(duplicate), 'shell');
      json(res, 201, { flow: duplicate, revision: 1 });
      return true;
    }
    if (segments[1] === 'flows' && segments[3] === 'export' && method === 'GET') {
      const record = currentFlow(segments[2] as string);
      const secretRefs = collectSecretRefs(
        record.flow as unknown as import('@intentbridge/protocol').JsonValue,
      );
      const confirmPlain = url.searchParams.get('confirm_plain') === 'true';
      if (secretRefs.size > 0 && !confirmPlain) {
        throw new HttpError(
          409,
          'ENCRYPTION_REQUIRED',
          'flow contains secret:// references; use encrypted export or pass confirm_plain=true',
          { secret_refs: [...secretRefs] },
        );
      }
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'content-disposition': `attachment; filename="${record.flow.flow_id}.json"`,
        'cache-control': 'no-store',
        ...(secretRefs.size > 0 ? { 'x-ib-warning': 'flow-contains-secret-references' } : {}),
      });
      res.end(JSON.stringify(record.flow, null, 2));
      return true;
    }
    if (
      segments[1] === 'flows' &&
      segments[3] === 'export' &&
      segments[4] === 'encrypted' &&
      method === 'POST'
    ) {
      const record = currentFlow(segments[2] as string);
      const body = await readObjectBody(req);
      if (typeof body.passphrase !== 'string' || body.passphrase.length < 8) {
        throw new HttpError(
          422,
          'PASSPHRASE_TOO_SHORT',
          'passphrase must be at least 8 characters',
        );
      }
      const pkg = encryptFlowPackage(record.flow, body.passphrase);
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'content-disposition': `attachment; filename="${record.flow.flow_id}.ibflow"`,
        'cache-control': 'no-store',
      });
      res.end(JSON.stringify(pkg, null, 2));
      return true;
    }
    if (segments[1] === 'flows' && segments[3] === 'runs') {
      const flowId = segments[2] as string;
      const record = currentFlow(flowId);
      if (method === 'GET') {
        json(res, 200, { runs: db.listRuns(flowId) });
        return true;
      }
      if (method === 'POST') {
        const body = await readObjectBody(req);
        if (
          body.auto_approve !== undefined ||
          body.pick !== undefined ||
          body.autoApprove !== undefined ||
          body.pickFirst !== undefined
        ) {
          throw new HttpError(
            400,
            'INVALID_BODY',
            'auto_approve/pick are not accepted; approvals and disambiguation require a human decision',
          );
        }
        if (body.variables !== undefined && !isPlainObject(body.variables)) {
          throw new HttpError(400, 'INVALID_BODY', 'variables must be an object');
        }
        const variables = (body.variables as Record<string, unknown> | undefined) ?? {};
        const execution = validateFlowForExecution(record.flow);
        if (!execution.ok) {
          throw new HttpError(
            422,
            'INVALID_IR',
            'flow is not runnable',
            validationPayload(execution),
          );
        }
        const coerced = coerceFlowVariables(record.flow, variables);
        if (coerced.errors.length > 0) {
          throw new HttpError(422, 'INVALID_VARIABLES', 'run variables are invalid', {
            errors: coerced.errors,
          });
        }
        const trigger = typeof body.trigger === 'string' ? body.trigger : 'manual';
        const startStepId =
          typeof body.start_step_id === 'string' && body.start_step_id.length > 0
            ? body.start_step_id
            : undefined;
        let runId: string;
        try {
          runId = runs.start(record.flow, {
            variables: coerced.variables,
            trigger,
            ...(startStepId ? { startStepId } : {}),
            singleStep: body.single_step === true,
          });
        } catch (error) {
          if (String((error as Error).message).includes('TOO_MANY_ACTIVE_RUNS')) {
            throw new HttpError(
              429,
              'TOO_MANY_ACTIVE_RUNS',
              '最多同时运行 2 个流程，请等待或取消其中一个',
            );
          }
          throw error;
        }
        json(res, 202, { run_id: runId, flow_id: flowId, revision: record.revision });
        return true;
      }
    }
    // -------------------------------------------------------------- runs
    if (segments[1] === 'runs' && segments.length === 2 && method === 'GET') {
      json(res, 200, { runs: db.listRuns() });
      return true;
    }
    if (segments[1] === 'runs' && segments.length === 3 && method === 'GET') {
      const runId = segments[2] as string;
      const run = db.getRun(runId);
      if (!run) throw new HttpError(404, 'RUN_NOT_FOUND', 'run not found');
      const after = Number(url.searchParams.get('after') ?? 0);
      json(res, 200, {
        run,
        events: db.listEvents(runId, Number.isFinite(after) ? after : 0, 2000),
        evidence: db.listEvidence(runId),
        active: runs.isActive(runId),
      });
      return true;
    }
    if (segments[1] === 'runs' && segments[3] === 'decision' && method === 'POST') {
      const runId = segments[2] as string;
      const body = await readObjectBody(req);
      if (typeof body.kind !== 'string' || body.kind.length === 0) {
        throw new HttpError(400, 'INVALID_BODY', 'kind is required');
      }
      if (!['approval', 'disambiguation', 'outcome', 'recovery'].includes(body.kind)) {
        throw new HttpError(400, 'INVALID_BODY', 'unknown decision kind');
      }
      const applied = runs.decide(runId, body.kind as never, body.value);
      json(res, applied ? 200 : 409, { applied });
      return true;
    }
    if (segments[1] === 'runs' && segments[3] === 'cancel' && method === 'POST') {
      const runId = segments[2] as string;
      const applied = runs.cancel(runId);
      json(res, applied ? 200 : 409, { cancelled: applied });
      return true;
    }
    if (segments[1] === 'runs' && segments[3] === 'evidence' && method === 'GET') {
      const runId = segments[2] as string;
      json(res, 200, { evidence: db.listEvidence(runId) });
      return true;
    }
    if (segments[1] === 'runs' && segments[3] === 'diagnostics' && method === 'GET') {
      const runId = segments[2] as string;
      const run = db.getRun(runId);
      if (!run) throw new HttpError(404, 'RUN_NOT_FOUND', 'run not found');
      const flowRecord = db.getFlow(run.flow_id);
      const bundle = redact(
        {
          generated_at: new Date().toISOString(),
          service: { name: 'intentbridge-shell', version: '0.1.0', schema_version: 1 },
          run,
          flow: flowRecord?.flow ?? null,
          events: db.listEvents(runId, 0, 5000),
          evidence: db.listEvidence(runId).map((item) => ({ ...item, path: '«local file»' })),
          settings: { ...runs.settings() },
          aliases: secrets.list().map((item) => item.alias),
        } as unknown as import('@intentbridge/protocol').JsonValue,
        { extraKeys: ['variables', 'password', 'token', 'secret', 'value'] },
      ) as Record<string, unknown>;
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'content-disposition': `attachment; filename="diagnostics-${runId}.json"`,
        'cache-control': 'no-store',
      });
      res.end(JSON.stringify(bundle, null, 2));
      return true;
    }
    // ---------------------------------------------------------- evidence
    if (segments[1] === 'evidence' && segments.length === 3 && method === 'GET') {
      const record = db.getEvidence(segments[2] as string);
      if (!record) throw new HttpError(404, 'EVIDENCE_NOT_FOUND', 'evidence not found');
      const evidenceRoot = realpathSync(resolve(dataDir, 'evidence'));
      const filePath = resolve(record.path);
      if (!isPathInside(evidenceRoot, filePath)) {
        throw new HttpError(403, 'FORBIDDEN', 'evidence path escapes the data directory');
      }
      if (!existsSync(filePath))
        throw new HttpError(404, 'EVIDENCE_NOT_FOUND', 'evidence file is gone');
      let realFile: string;
      try {
        realFile = realpathSync(filePath);
      } catch {
        throw new HttpError(404, 'EVIDENCE_NOT_FOUND', 'evidence file is gone');
      }
      if (!isPathInside(evidenceRoot, realFile)) {
        throw new HttpError(403, 'FORBIDDEN', 'evidence symlink escapes the data directory');
      }
      let size: number;
      try {
        size = statSync(filePath).size;
      } catch {
        throw new HttpError(404, 'EVIDENCE_NOT_FOUND', 'evidence file is gone');
      }
      sendFile(res, filePath, {
        'content-type': 'image/png',
        'content-length': String(size),
        'cache-control': 'no-store',
        'x-content-type-options': 'nosniff',
      });
      return true;
    }
    // ---------------------------------------------------------- settings
    if (segments[1] === 'settings' && segments.length === 2) {
      if (method === 'GET') {
        json(res, 200, {
          settings: runs.settings(),
          defaults: defaultSettings(),
          data_dir: dataDir,
        });
        return true;
      }
      if (method === 'PUT') {
        const body = await readObjectBody(req);
        const values = validateSettings(body);
        for (const [key, value] of Object.entries(values)) db.setSetting(key, value);
        json(res, 200, { settings: runs.settings() });
        return true;
      }
    }
    // ----------------------------------------------------------- secrets
    if (segments[1] === 'secrets') {
      if (segments.length === 2 && method === 'GET') {
        json(res, 200, { aliases: secrets.list() });
        return true;
      }
      if (segments.length === 3 && method === 'PUT') {
        const alias = segments[2] as string;
        const body = await readObjectBody(req);
        if (typeof body.value !== 'string')
          throw new HttpError(400, 'INVALID_BODY', 'value is required');
        try {
          secrets.set(alias, body.value);
        } catch (error) {
          throw new HttpError(422, 'INVALID_ALIAS', String((error as Error).message));
        }
        json(res, 200, { alias, stored: true });
        return true;
      }
      if (segments.length === 3 && method === 'DELETE') {
        json(res, 200, { deleted: secrets.delete(segments[2] as string) });
        return true;
      }
    }
    // -------------------------------------------------------- recordings
    if (segments[1] === 'recordings') {
      if (segments.length === 2 && method === 'GET') {
        json(res, 200, { recordings: db.listRecordings() });
        return true;
      }
      if (segments.length === 2 && method === 'POST') {
        const id = `rec-${randomUUID()}`;
        db.createRecording(id);
        json(res, 201, { id, status: 'recording' });
        return true;
      }
      if (segments.length === 3 && method === 'GET') {
        const recording = db.getRecording(segments[2] as string);
        if (!recording) throw new HttpError(404, 'RECORDING_NOT_FOUND', 'recording not found');
        json(res, 200, recording);
        return true;
      }
      if (segments.length === 4 && segments[3] === 'events' && method === 'POST') {
        const body = await readObjectBody(req);
        if (!Array.isArray(body.events))
          throw new HttpError(400, 'INVALID_BODY', 'events must be an array');
        db.appendRecordingEvents(segments[2] as string, body.events.slice(0, 500));
        json(res, 200, { appended: body.events.length });
        return true;
      }
      if (segments.length === 4 && segments[3] === 'finish' && method === 'POST') {
        const recordingId = segments[2] as string;
        const recording = db.getRecording(recordingId);
        if (!recording) throw new HttpError(404, 'RECORDING_NOT_FOUND', 'recording not found');
        const body = await readObjectBody(req);
        const name = typeof body.name === 'string' ? body.name : '录制的 Web 流程';
        let built: ReturnType<typeof buildFlowFromRecording>;
        try {
          built = buildFlowFromRecording(
            {
              events: recording.events as Recording['events'],
              warnings: recording.warnings,
              started_at: Date.parse(recording.started_at),
              stopped_at: recording.finished_at ? Date.parse(recording.finished_at) : Date.now(),
            },
            { name },
          );
        } catch (error) {
          throw new HttpError(422, 'EMPTY_RECORDING', String((error as Error).message));
        }
        const validation = validateFlowForExecution(built.flow);
        if (!validation.ok) {
          throw new HttpError(
            422,
            'INVALID_IR',
            'recorded flow failed validation',
            validationPayload(validation),
          );
        }
        const exists = db.getFlow(built.flow.flow_id);
        const flow = exists ? { ...built.flow, flow_id: randomUUID() } : built.flow;
        db.createFlow(flow, hashJson(flow), 'web-recorder');
        db.finishRecording(recordingId, flow.flow_id, built.warnings, recording.events);
        json(res, 201, {
          flow,
          warnings: built.warnings,
          validation: validationPayload(validation),
        });
        return true;
      }
      if (segments.length === 4 && segments[3] === 'cancel' && method === 'POST') {
        const recording = db.getRecording(segments[2] as string);
        if (!recording) throw new HttpError(404, 'RECORDING_NOT_FOUND', 'recording not found');
        db.finishRecording(
          recording.id,
          null,
          recording.warnings.concat('cancelled by user'),
          recording.events,
        );
        json(res, 200, { cancelled: true });
        return true;
      }
    }
    if (segments[1] === 'stats' && method === 'GET') {
      json(res, 200, db.stats());
      return true;
    }
    if (segments[1] === 'maintenance' && segments[2] === 'cleanup' && method === 'POST') {
      runs.cleanupEvidence();
      json(res, 200, { ok: true, stats: db.stats() });
      return true;
    }
    if (segments[1] === 'maintenance' && segments[2] === 'backup' && method === 'POST') {
      const path = db.backup('manual');
      json(res, 200, { path });
      return true;
    }
    if (segments[1] === 'diagnostics' && method === 'GET') {
      const bundle = redact(
        {
          generated_at: new Date().toISOString(),
          stats: db.stats(),
          settings: runs.settings(),
          flows: db.listFlows(),
          runs: db.listRuns().slice(0, 50),
          aliases: secrets.list().map((item) => item.alias),
        } as unknown as import('@intentbridge/protocol').JsonValue,
        { extraKeys: ['variables', 'password', 'token', 'secret', 'value'] },
      );
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'content-disposition': 'attachment; filename="intentbridge-diagnostics.json"',
        'cache-control': 'no-store',
      });
      res.end(JSON.stringify(bundle, null, 2));
      return true;
    }
    throw new HttpError(404, 'NOT_FOUND', 'unknown API endpoint');
  };

  const staticFile = async (res: ServerResponse, pathname: string): Promise<boolean> => {
    const normalized = pathname === '/' ? '/index.html' : pathname;
    if (!/^\/(index\.html|ui\.js|ui\.css|favicon\.ico)$/.test(normalized)) return false;
    const filePath = join(uiDir, normalized);
    if (!isPathInside(uiDir, filePath)) return false;
    if (!existsSync(filePath)) {
      if (normalized === '/index.html') {
        text(
          res,
          503,
          'IntentBridge UI has not been built. Run: pnpm --filter @intentbridge/web-shell build',
        );
        return true;
      }
      return false;
    }
    const types: Record<string, string> = {
      '.html': 'text/html; charset=utf-8',
      '.js': 'text/javascript; charset=utf-8',
      '.css': 'text/css; charset=utf-8',
      '.ico': 'image/x-icon',
    };
    const headers: Record<string, string> = {
      'content-type': types[extname(filePath)] ?? 'application/octet-stream',
      'cache-control': 'no-store',
      'x-content-type-options': 'nosniff',
      'referrer-policy': 'no-referrer',
      'content-security-policy':
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
    };
    sendFile(res, filePath, headers);
    return true;
  };

  const server = createServer((req, res) => {
    void (async () => {
      try {
        const hostHeader = req.headers.host;
        if (typeof hostHeader === 'string' && hostHeader.length > 0) {
          try {
            new URL(`http://${hostHeader}`);
          } catch {
            throw new HttpError(400, 'INVALID_HOST', 'malformed Host header');
          }
        }
        let url: URL;
        try {
          url = new URL(req.url ?? '/', 'http://127.0.0.1');
        } catch {
          throw new HttpError(400, 'INVALID_URL', 'malformed request URL');
        }
        const port = (server.address() as { port?: number } | null)?.port ?? 0;
        if (req.method === 'OPTIONS') {
          res.writeHead(204);
          res.end();
          return;
        }
        if (await api(req, res, url, port)) return;
        if (req.method === 'GET' && (await staticFile(res, url.pathname))) return;
        throw new HttpError(404, 'NOT_FOUND', 'not found');
      } catch (error) {
        if (res.headersSent) {
          res.end();
          return;
        }
        if (error instanceof HttpError) {
          json(res, error.status, {
            error: { code: error.code, message: error.message },
            ...(error.detail !== undefined ? { detail: error.detail } : {}),
          });
        } else {
          json(res, 500, {
            error: {
              code: 'INTERNAL_ERROR',
              message: String((error as Error).message ?? error),
            },
          });
        }
      }
    })();
  });

  await new Promise<void>((resolvePromise, reject) => {
    server.once('error', reject);
    server.listen(options.port ?? Number(process.env.IB_SHELL_PORT ?? 4319), host, () =>
      resolvePromise(),
    );
  });
  const address = server.address() as { port: number };
  const url = `http://${host}:${address.port}/?token=${encodeURIComponent(token)}`;

  return {
    server,
    port: address.port,
    token,
    url,
    db,
    secrets,
    runs,
    close: async () => {
      await new Promise<void>((resolvePromise) => server.close(() => resolvePromise()));
      db.close();
    },
  };
}

export function currentSchemaFingerprint(): string {
  return hashJson({ service: 'intentbridge-shell', version: 1 });
}
