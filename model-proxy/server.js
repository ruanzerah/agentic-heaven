#!/usr/bin/env node
'use strict';

/*
 * model-proxy: gateway unico de modelos/providers para os agentes.
 *
 * - Os agentes recebem apenas MODEL_PROXY_URL (ex.: http://model-proxy:4000/v1)
 *   e nunca chaves de provider.
 * - Providers (inclusive adicionados pelo operador via API admin) ficam neste
 *   container, com chaves somente no ambiente/estado 0600 do proxy.
 * - Suporta rotas OpenAI-compatible /v1/chat/completions e /v1/responses,
 *   adaptando providers "responses-only" (chat<->responses), headers/UA,
 *   rate-limit serializado, retry/fallback por alias, catalogo sincronizado,
 *   uso/budget e aliases usados pelo rule engine deterministico.
 */

const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const path = require('node:path');
const translate = require('./translate');

const VERSION = '1.0.0';
const DEFAULT_DATA_DIR = '/data';
const DEFAULT_PORT = 4000;
const DEFAULT_BIND = '0.0.0.0';
const MAX_BODY_BYTES = 32 * 1024 * 1024;
const MAX_COLLECT_BYTES = 16 * 1024 * 1024;
const RETRYABLE_SAME_TARGET = new Set([429, 502, 503, 504]);
const FALLBACK_STATUSES = new Set([401, 403, 404, 408, 409, 429, 500, 502, 503, 504]);
const HOP_HEADERS = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
]);
const FORBIDDEN_PROVIDER_HEADERS = new Set([
  'host',
  'connection',
  'content-length',
  'transfer-encoding',
  'authorization',
  'proxy-authorization',
]);

function log(message) {
  process.stderr.write(`model-proxy: ${message}\n`);
}

function sendJson(res, status, body, extraHeaders) {
  if (res.headersSent) {
    try {
      res.destroy();
    } catch {}
    return;
  }
  const payload = JSON.stringify(body);
  res.writeHead(status, {
    'content-type': 'application/json',
    'content-length': Buffer.byteLength(payload),
    'cache-control': 'no-store',
    ...(extraHeaders || {}),
  });
  res.end(payload);
}

function apiError(res, status, message, type) {
  sendJson(res, status, { error: { message, type: type || 'proxy_error' } });
}

function safeEqual(a, b) {
  const ah = crypto.createHash('sha256').update(String(a)).digest();
  const bh = crypto.createHash('sha256').update(String(b)).digest();
  return crypto.timingSafeEqual(ah, bh);
}

function readJsonFile(file, fallback) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch {
    return fallback;
  }
}

function writeJsonFile(file, value, mode = 0o600) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const tmp = `${file}.tmp-${process.pid}-${crypto.randomBytes(4).toString('hex')}`;
  fs.writeFileSync(tmp, JSON.stringify(value, null, 2), { mode });
  fs.renameSync(tmp, file);
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function asNonEmptyString(value, field, max = 256) {
  if (typeof value !== 'string') {
    throw new Error(`${field} deve ser string`);
  }
  const trimmed = value.trim();
  if (!trimmed) throw new Error(`${field} e obrigatorio`);
  if (trimmed.length > max) throw new Error(`${field} excede ${max} caracteres`);
  return trimmed;
}

function validateIdentifier(value, field) {
  const text = asNonEmptyString(value, field, 64);
  if (!/^[a-z0-9][a-z0-9._-]{0,63}$/.test(text)) {
    throw new Error(`${field} invalido (use [a-z0-9][a-z0-9._-]*)`);
  }
  return text;
}

function validateBaseUrl(raw, allowInsecure) {
  let url;
  try {
    url = new URL(String(raw));
  } catch {
    throw new Error('base_url invalido');
  }
  if (url.username || url.password) {
    throw new Error('base_url nao pode conter credenciais');
  }
  if (url.protocol === 'https:') {
    // ok
  } else if (url.protocol === 'http:' && allowInsecure) {
    // permitido apenas em testes locais explicitamente
  } else {
    throw new Error('base_url deve usar https (http somente com MODEL_PROXY_ALLOW_INSECURE_HTTP=1)');
  }
  if (!url.hostname) throw new Error('base_url sem host');
  url.search = '';
  url.hash = '';
  return url.toString().replace(/\/+$/, '');
}

function validateHeaders(raw) {
  if (raw === undefined || raw === null) return {};
  if (!isPlainObject(raw)) throw new Error('headers deve ser objeto');
  const out = {};
  for (const [rawName, rawValue] of Object.entries(raw)) {
    const name = String(rawName).trim().toLowerCase();
    if (!/^[a-z0-9!#$%&'*+.^_`|~-]+$/.test(name)) {
      throw new Error(`header invalido: ${rawName}`);
    }
    if (FORBIDDEN_PROVIDER_HEADERS.has(name)) {
      throw new Error(`header nao permitido no provider: ${name}`);
    }
    if (typeof rawValue !== 'string' || /[\r\n]/.test(rawValue)) {
      throw new Error(`valor invalido para header ${name}`);
    }
    out[name] = rawValue;
  }
  return out;
}

function normalizeWire(value) {
  const wire = value === undefined || value === null ? 'chat' : String(value).trim().toLowerCase();
  if (!['chat', 'responses', 'auto'].includes(wire)) {
    throw new Error('wire deve ser chat, responses ou auto');
  }
  return wire;
}

const PRICING_FIELDS = [
  'input_per_million',
  'output_per_million',
  'cache_read_per_million',
  'cache_write_per_million',
];

function isPricingComplete(pricing) {
  if (!isPlainObject(pricing)) return false;
  const input = Number(pricing.input_per_million);
  const output = Number(pricing.output_per_million);
  return (
    pricing.input_per_million !== undefined &&
    pricing.output_per_million !== undefined &&
    Number.isFinite(input) &&
    Number.isFinite(output) &&
    input >= 0 &&
    output >= 0
  );
}

function normalizePricing(raw, field = 'pricing') {
  if (raw === undefined || raw === null) return null;
  if (!isPlainObject(raw)) throw new Error(`${field} deve ser objeto`);
  if (raw.input_per_million === undefined || raw.input_per_million === null || raw.input_per_million === '') {
    throw new Error(`${field}.input_per_million e obrigatorio`);
  }
  if (raw.output_per_million === undefined || raw.output_per_million === null || raw.output_per_million === '') {
    throw new Error(`${field}.output_per_million e obrigatorio`);
  }
  const pricing = {};
  for (const key of PRICING_FIELDS) {
    if (raw[key] === undefined || raw[key] === null || raw[key] === '') continue;
    const value = Number(raw[key]);
    if (!Number.isFinite(value) || value < 0) {
      throw new Error(`${field}.${key} deve ser numero >= 0`);
    }
    pricing[key] = value;
  }
  return pricing;
}

function normalizeProvider(raw, { allowInsecure, partial = null, existing = null } = {}) {
  if (!isPlainObject(raw)) throw new Error('provider deve ser objeto');
  const base = existing ? { ...existing } : {};
  // Chaves nao sao mescladas por padrao; atualizacoes so trocam quando enviadas.
  if (existing) {
    delete base.api_key;
    base.api_key = existing.api_key || '';
    base.api_key_env = existing.api_key_env || '';
  }
  const merged = { ...base, ...raw };
  if (raw && Object.prototype.hasOwnProperty.call(raw, 'responsesOnly') && raw.wire === undefined) {
    merged.wire = raw.responsesOnly === true ? 'responses' : 'chat';
  }
  const id = existing ? existing.id : validateIdentifier(merged.id, 'id');
  if (existing && raw.id !== undefined && String(raw.id) !== existing.id) {
    throw new Error('id do provider nao pode mudar');
  }
  let maxConcurrent = null;
  if (merged.max_concurrent !== undefined && merged.max_concurrent !== null && merged.max_concurrent !== '') {
    const parsed = Number(merged.max_concurrent);
    if (!Number.isInteger(parsed) || parsed < 1) {
      throw new Error('max_concurrent deve ser inteiro >= 1');
    }
    maxConcurrent = parsed;
  }
  const provider = {
    id,
    name: merged.name ? String(merged.name).slice(0, 128) : id,
    base_url: validateBaseUrl(merged.base_url, allowInsecure),
    wire: normalizeWire(merged.wire),
    headers: validateHeaders(raw && raw.headers !== undefined ? raw.headers : existing ? existing.headers : {}),
    api_key_env:
      merged.api_key_env === undefined || merged.api_key_env === ''
        ? ''
        : String(merged.api_key_env).trim(),
    api_key: '',
    rate_limit_rpm: Number(merged.rate_limit_rpm) > 0 ? Number(merged.rate_limit_rpm) : 0,
    max_concurrent: maxConcurrent,
    pricing:
      merged.pricing === undefined
        ? null
        : normalizePricing(merged.pricing, 'provider.pricing'),
    enabled: merged.enabled !== false,
  };
  if (provider.api_key_env && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(provider.api_key_env)) {
    throw new Error('api_key_env invalido');
  }
  // Se api_key explicitamente enviada na atualizacao, usa; se '' limpa.
  if (raw && Object.prototype.hasOwnProperty.call(raw, 'api_key')) {
    if (raw.api_key !== null && typeof raw.api_key !== 'string') {
      throw new Error('api_key deve ser string');
    }
    provider.api_key = typeof raw.api_key === 'string' ? raw.api_key.trim() : '';
  } else if (existing && existing.api_key && !('api_key_env' in raw && raw.api_key_env)) {
    provider.api_key = existing.api_key;
  }
  if (partial && !raw.base_url) provider.base_url = base.base_url;
  return provider;
}

function normalizeAliasTarget(raw) {
  if (typeof raw === 'string') {
    const idx = raw.indexOf('/');
    if (idx <= 0 || idx === raw.length - 1) {
      throw new Error(`target de alias invalido: ${raw} (use provider/model)`);
    }
    return {
      provider: validateIdentifier(raw.slice(0, idx), 'target.provider'),
      model: raw.slice(idx + 1).trim(),
    };
  }
  if (!isPlainObject(raw)) throw new Error('target de alias deve ser string ou objeto');
  const target = {
    provider: validateIdentifier(raw.provider, 'target.provider'),
    model: asNonEmptyString(raw.model, 'target.model', 256),
  };
  if (raw.wire !== undefined) {
    const wire = normalizeWire(raw.wire);
    if (wire === 'auto') throw new Error('target.wire deve ser chat ou responses');
    target.wire = wire;
  }
  if (raw.effort !== undefined && raw.effort !== '') {
    target.effort = asNonEmptyString(raw.effort, 'target.effort', 32);
  }
  if (raw.pricing !== undefined) {
    target.pricing = normalizePricing(raw.pricing, 'target.pricing');
  }
  return target;
}

function normalizeAlias(raw) {
  const rawTargets = Array.isArray(raw) ? raw : raw && raw.targets;
  if (!Array.isArray(rawTargets) || rawTargets.length === 0) {
    throw new Error('alias exige targets nao vazio');
  }
  if (rawTargets.length > 32) throw new Error('alias excede 32 targets');
  return { targets: rawTargets.map(normalizeAliasTarget) };
}

class Store {
  constructor({ dataDir, configFile, config, env, allowInsecure }) {
    this.dataDir = dataDir;
    this.env = env || process.env;
    this.allowInsecure = allowInsecure;
    this.providersFile = path.join(dataDir, 'providers.json');
    this.aliasesFile = path.join(dataDir, 'aliases.json');
    this.version = 0;
    const stored = readJsonFile(this.providersFile, null);
    const storedAliases = readJsonFile(this.aliasesFile, null);
    const seed = config || (configFile ? readJsonFile(configFile, null) : null);
    if (!isPlainObject(seed)) {
      if (!isPlainObject(stored) || !isPlainObject(storedAliases)) {
        throw new Error('estado de providers/aliases ausente e config inicial invalida');
      }
    }
    const providers = new Map();
    const rawProviders = isPlainObject(stored)
      ? stored.providers || []
      : (seed && seed.providers) || [];
    for (const raw of Array.isArray(rawProviders) ? rawProviders : []) {
      const provider = normalizeProvider(raw, { allowInsecure });
      providers.set(provider.id, provider);
    }
    const aliases = {};
    const rawAliases = isPlainObject(storedAliases)
      ? storedAliases.aliases || {}
      : (seed && seed.aliases) || {};
    for (const [name, raw] of Object.entries(isPlainObject(rawAliases) ? rawAliases : {})) {
      const aliasName = validateIdentifier(name, 'alias');
      aliases[aliasName] = normalizeAlias(raw);
      for (const target of aliases[aliasName].targets) {
        if (!providers.has(target.provider)) {
          throw new Error(`alias ${aliasName} referencia provider inexistente: ${target.provider}`);
        }
      }
    }
    this.providers = providers;
    this.aliases = aliases;
    if (!isPlainObject(stored) || !isPlainObject(storedAliases)) this.persist();
  }

  persist() {
    writeJsonFile(this.providersFile, { providers: Array.from(this.providers.values()) }, 0o600);
    writeJsonFile(this.aliasesFile, { aliases: this.aliases }, 0o600);
  }

  keyFor(provider) {
    if (provider.api_key_env) {
      const value = this.env[provider.api_key_env];
      if (typeof value === 'string' && value.trim()) return value.trim();
    }
    if (provider.api_key) return provider.api_key;
    return '';
  }

  hasKey(provider) {
    return Boolean(this.keyFor(provider));
  }

  providerSnapshot(provider) {
    const keyConfigured = this.hasKey(provider);
    return {
      id: provider.id,
      name: provider.name,
      base_url: provider.base_url,
      wire: provider.wire,
      headers: provider.headers,
      api_key_env: provider.api_key_env,
      key_configured: keyConfigured,
      rate_limit_rpm: provider.rate_limit_rpm,
      max_concurrent: provider.max_concurrent,
      ...(provider.pricing ? { pricing: provider.pricing } : {}),
      enabled: provider.enabled,
    };
  }

  listProviders() {
    return Array.from(this.providers.values())
      .map((p) => this.providerSnapshot(p))
      .sort((a, b) => a.id.localeCompare(b.id));
  }

  upsertProvider(raw, id) {
    const existing = id ? this.providers.get(id) : null;
    if (id && !existing) throw Object.assign(new Error(`provider ${id} nao existe`), { status: 404 });
    const provider = normalizeProvider(raw, { allowInsecure: this.allowInsecure, existing });
    this.providers.set(provider.id, provider);
    this.version += 1;
    this.persist();
    return provider;
  }

  deleteProvider(id) {
    if (!this.providers.has(id)) throw Object.assign(new Error(`provider ${id} nao existe`), { status: 404 });
    const usedBy = Object.entries(this.aliases)
      .filter(([, alias]) => alias.targets.some((t) => t.provider === id))
      .map(([name]) => name);
    if (usedBy.length) {
      throw Object.assign(
        new Error(`provider ${id} em uso pelos aliases: ${usedBy.join(', ')}`),
        { status: 409 },
      );
    }
    this.providers.delete(id);
    this.version += 1;
    this.persist();
  }

  setAlias(name, raw) {
    const aliasName = validateIdentifier(name, 'alias');
    const alias = normalizeAlias(raw);
    for (const target of alias.targets) {
      if (!this.providers.has(target.provider)) {
        throw new Error(`target referencia provider inexistente: ${target.provider}`);
      }
    }
    this.aliases[aliasName] = alias;
    this.version += 1;
    this.persist();
    return { name: aliasName, ...alias };
  }

  deleteAlias(name) {
    if (!this.aliases[name]) throw Object.assign(new Error(`alias ${name} nao existe`), { status: 404 });
    delete this.aliases[name];
    this.version += 1;
    this.persist();
  }

  listAliases() {
    return Object.fromEntries(
      Object.entries(this.aliases).sort(([a], [b]) => a.localeCompare(b)),
    );
  }
}

function normalizeCatalogModel(providerId, item) {
  if (!isPlainObject(item)) return null;
  const id = item.id || item.slug;
  if (typeof id !== 'string' || !id.trim()) return null;
  const modelId = id.trim();
  const context = Number(item.context_length || item.context_window || item.max_context_window) || 0;
  const maxOutput = Number(item.max_output_tokens) || 0;
  let efforts = [];
  if (Array.isArray(item.supported_reasoning_levels)) {
    efforts = item.supported_reasoning_levels
      .map((level) => (isPlainObject(level) ? level.effort : level))
      .filter((level) => typeof level === 'string' && level && level !== 'none');
  } else if (Array.isArray(item.reasoning_efforts)) {
    efforts = item.reasoning_efforts.filter((level) => typeof level === 'string');
  } else if (Array.isArray(item.reasoning_options)) {
    for (const option of item.reasoning_options) {
      if (isPlainObject(option) && option.type === 'effort' && Array.isArray(option.values)) {
        efforts.push(...option.values.filter((v) => typeof v === 'string' && v !== 'none'));
      }
    }
  }
  const entry = {
    id: modelId,
    object: 'model',
    provider: providerId,
    owned_by: providerId,
    name: typeof item.name === 'string' && item.name ? item.name : modelId,
  };
  if (context > 0) entry.context_window = context;
  if (maxOutput > 0) entry.max_output_tokens = maxOutput;
  if (efforts.length) entry.reasoning_efforts = Array.from(new Set(efforts));
  if (isPlainObject(item.pricing)) {
    const pricing = {};
    for (const key of ['input_per_million', 'output_per_million', 'cache_read_per_million', 'cache_write_per_million']) {
      if (Number.isFinite(Number(item.pricing[key]))) pricing[key] = Number(item.pricing[key]);
    }
    if (isPricingComplete(pricing)) entry.pricing = pricing;
  } else if (isPlainObject(item.cost)) {
    const input = Number(item.cost.input);
    const output = Number(item.cost.output);
    if (Number.isFinite(input) && Number.isFinite(output)) {
      entry.pricing = {
        input_per_million: input,
        output_per_million: output,
      };
    }
  }
  return entry;
}

class Catalog {
  constructor({ store, dataDir, env, fetchImpl, timeoutMs }) {
    this.store = store;
    this.file = path.join(dataDir, 'catalog.json');
    this.env = env || process.env;
    this.fetchImpl = fetchImpl || fetch;
    this.timeoutMs = timeoutMs || Number(env.MODEL_PROXY_CATALOG_TIMEOUT_MS) || 15000;
    const loaded = readJsonFile(this.file, null);
    this.data = isPlainObject(loaded) && isPlainObject(loaded.providers)
      ? loaded
      : { updated_at: null, providers: {}, models: [] };
    this.syncing = null;
  }

  snapshot() {
    const providers = {};
    for (const [id, entry] of Object.entries(this.data.providers || {})) {
      providers[id] = {
        ok: entry.ok !== false,
        error: entry.error || null,
        updated_at: entry.updated_at || null,
        model_count: Array.isArray(entry.models) ? entry.models.length : 0,
      };
    }
    return {
      updated_at: this.data.updated_at || null,
      model_count: Array.isArray(this.data.models) ? this.data.models.length : 0,
      providers,
      models: this.data.models || [],
    };
  }

  listModels() {
    return (this.data.models || []).map((model) => ({
      id: `${model.provider}/${model.id}`,
      object: 'model',
      created: 0,
      owned_by: model.provider,
      provider: model.provider,
      model: model.id,
      name: model.name,
      ...(model.context_window ? { context_window: model.context_window } : {}),
      ...(model.max_output_tokens ? { max_output_tokens: model.max_output_tokens } : {}),
      ...(model.reasoning_efforts ? { reasoning_efforts: model.reasoning_efforts } : {}),
      ...(model.pricing ? { pricing: model.pricing } : {}),
    }));
  }

  findPricing(providerId, modelId) {
    const models = this.data.models || [];
    const exact = models.find((m) => m.provider === providerId && m.id === modelId);
    return exact && exact.pricing ? exact.pricing : null;
  }

  async fetchProviderModels(provider) {
    const key = this.store.keyFor(provider);
    if (!key) {
      return { ok: false, error: `chave ausente${provider.api_key_env ? ` (${provider.api_key_env})` : ''}`, models: [] };
    }
    const headers = {
      accept: 'application/json',
      'user-agent': 'exodus-model-proxy/1',
      ...provider.headers,
      authorization: `Bearer ${key}`,
    };
    let lastError = '';
    for (let attempt = 0; attempt < 2; attempt += 1) {
      try {
        const response = await this.fetchImpl(`${provider.base_url}/models`, {
          method: 'GET',
          headers,
          signal: AbortSignal.timeout(this.timeoutMs),
        });
        const text = await response.text();
        if (!response.ok) {
          lastError = `HTTP ${response.status}: ${text.slice(0, 160)}`;
          if (attempt === 0 && (response.status === 429 || response.status >= 500)) {
            await new Promise((r) => setTimeout(r, 300));
            continue;
          }
          return { ok: false, error: lastError, models: [] };
        }
        let data;
        try {
          data = JSON.parse(text);
        } catch {
          return { ok: false, error: `resposta /models nao-JSON (${text.slice(0, 80)})`, models: [] };
        }
        const candidates = [];
        if (Array.isArray(data)) candidates.push(...data);
        if (isPlainObject(data)) {
          if (Array.isArray(data.data)) candidates.push(...data.data);
          if (Array.isArray(data.models)) candidates.push(...data.models);
        }
        const models = [];
        const seen = new Set();
        for (const item of candidates) {
          const entry = normalizeCatalogModel(provider.id, item);
          if (entry && !seen.has(entry.id)) {
            seen.add(entry.id);
            models.push(entry);
          }
        }
        return { ok: true, error: '', models };
      } catch (error) {
        lastError = String((error && error.message) || error);
        if (attempt === 0) {
          await new Promise((r) => setTimeout(r, 250));
          continue;
        }
      }
    }
    return { ok: false, error: lastError || 'falha desconhecida', models: [] };
  }

  async sync() {
    if (this.syncing) return this.syncing;
    this.syncing = (async () => {
      const now = new Date().toISOString();
      const providers = {};
      const allModels = [];
      const summary = { at: now, providers: {} };
      for (const provider of this.store.providers.values()) {
        if (!provider.enabled) {
          const previous = (this.data.providers || {})[provider.id];
          providers[provider.id] = {
            ok: true,
            error: null,
            updated_at: previous ? previous.updated_at : null,
            models: previous ? previous.models : [],
          };
          summary.providers[provider.id] = { ok: true, skipped: true };
          continue;
        }
        const result = await this.fetchProviderModels(provider);
        const previous = (this.data.providers || {})[provider.id];
        const models = result.ok
          ? result.models
          : previous && Array.isArray(previous.models)
            ? previous.models
            : [];
        providers[provider.id] = {
          ok: result.ok,
          error: result.error || null,
          updated_at: result.ok ? now : previous ? previous.updated_at : null,
          models,
        };
        summary.providers[provider.id] = { ok: result.ok, error: result.error || null, model_count: models.length };
        allModels.push(...models);
      }
      this.data = { updated_at: now, providers, models: allModels };
      try {
        writeJsonFile(this.file, this.data, 0o644);
      } catch (error) {
        log(`aviso: nao consegui persistir catalogo: ${error.message || error}`);
      }
      return summary;
    })();
    try {
      return await this.syncing;
    } finally {
      this.syncing = null;
    }
  }
}

function normalizeUsage(raw) {
  if (!isPlainObject(raw)) return null;
  const input = Number(raw.input_tokens ?? raw.prompt_tokens ?? 0);
  const output = Number(raw.output_tokens ?? raw.completion_tokens ?? 0);
  if (!Number.isFinite(input) && !Number.isFinite(output)) return null;
  return {
    input: Number.isFinite(input) ? input : 0,
    output: Number.isFinite(output) ? output : 0,
  };
}

function usageFromObject(obj) {
  if (!isPlainObject(obj)) return null;
  const direct = normalizeUsage(obj.usage);
  if (direct) return direct;
  if (isPlainObject(obj.response)) {
    const nested = normalizeUsage(obj.response.usage);
    if (nested) return nested;
  }
  return null;
}

const PRE_CONNECT_ERROR_CODES = new Set([
  'ECONNREFUSED',
  'ENOTFOUND',
  'EAI_AGAIN',
  'EHOSTUNREACH',
  'ENETUNREACH',
]);

// Erros que comprovadamente acontecem antes de o corpo da requisicao chegar
// ao provider; qualquer outro erro de transporte e ambiguo (pode ter sido
// processado/cobrado) e deve ser contabilizado conservadoramente.
function isPreConnectError(error) {
  const code = error && error.code ? String(error.code) : '';
  if (!code) return false;
  return (
    PRE_CONNECT_ERROR_CODES.has(code) ||
    code.startsWith('ERR_TLS_') ||
    code.startsWith('CERT_') ||
    code === 'DEPTH_ZERO_SELF_SIGNED_CERT' ||
    code === 'SELF_SIGNED_CERT_IN_CHAIN' ||
    code === 'UNABLE_TO_VERIFY_LEAF_SIGNATURE'
  );
}

function nextSseEventSeparator(buffer) {
  const match = /\r?\n\r?\n/.exec(buffer);
  if (!match) return null;
  return { index: match.index, length: match[0].length };
}

function createSseUsageParser() {
  let buffer = '';
  let input = 0;
  let output = 0;
  const feedChunk = (chunk) => {
    buffer += Buffer.isBuffer(chunk) ? chunk.toString('utf8') : String(chunk);
    if (buffer.length > 1024 * 1024) buffer = buffer.slice(-512 * 1024);
    let idx;
    while ((idx = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, idx).trim();
      buffer = buffer.slice(idx + 1);
      if (!line.startsWith('data:')) continue;
      const data = line.slice(5).trim();
      if (!data || data === '[DONE]') continue;
      try {
        const parsed = JSON.parse(data);
        const usage = usageFromObject(parsed);
        if (usage) {
          input = Math.max(input, usage.input);
          output = Math.max(output, usage.output);
        }
      } catch {
        // evento SSE parcial/nao-JSON; ignora
      }
    }
  };
  return {
    feed: feedChunk,
    result: () => ({ input, output }),
  };
}

class UsageTracker {
  constructor({ dataDir, env, catalog, budgetUsd }) {
    this.file = path.join(dataDir, 'usage.json');
    this.catalog = catalog;
    const loaded = readJsonFile(this.file, null);
    this.data = isPlainObject(loaded)
      ? loaded
      : {
          requests: 0,
          input_tokens: 0,
          output_tokens: 0,
          cost_usd: 0,
          unpriced_requests: 0,
          unpriced_input_tokens: 0,
          unpriced_output_tokens: 0,
          by_alias: {},
          by_provider: {},
          updated_at: null,
        };
    this.limitUsd = Number(budgetUsd) > 0 ? Number(budgetUsd) : 0;
    const defaultOutput = Number(env && env.MODEL_PROXY_BUDGET_DEFAULT_OUTPUT_TOKENS);
    this.defaultOutputTokens =
      Number.isFinite(defaultOutput) && defaultOutput > 0 ? Math.floor(defaultOutput) : 1024;
    this.reservations = new Map();
    this.nextReservation = 0;
  }

  pricingFor(provider, target) {
    let pricing = null;
    if (target && target.pricing) pricing = target.pricing;
    else {
      if (provider && target) pricing = this.catalog.findPricing(provider.id, target.model);
      if (!isPricingComplete(pricing) && provider && provider.pricing) pricing = provider.pricing;
    }
    return isPricingComplete(pricing) ? pricing : null;
  }

  costFor(pricing, inputTokens, outputTokens) {
    if (!isPricingComplete(pricing)) return 0;
    return (
      (Number(inputTokens) / 1e6) * (Number(pricing.input_per_million) || 0) +
      (Number(outputTokens) / 1e6) * (Number(pricing.output_per_million) || 0)
    );
  }

  estimateRequest(pricing, body) {
    const promptPart = JSON.stringify({
      messages: body.messages,
      input: body.input,
      instructions: body.instructions,
      system: body.system,
      tools: body.tools,
      tool_choice: body.tool_choice,
      reasoning: body.reasoning,
      reasoning_effort: body.reasoning_effort,
    });
    const inputTokens = Math.max(1, Math.ceil((promptPart || '').length / 4));
    const explicitOutput = Number(
      body.max_tokens ?? body.max_completion_tokens ?? body.max_output_tokens ?? 0,
    );
    const outputTokens =
      Number.isFinite(explicitOutput) && explicitOutput > 0
        ? Math.floor(explicitOutput)
        : this.defaultOutputTokens;
    return {
      inputTokens,
      outputTokens,
      cost: pricing ? Math.max(0, this.costFor(pricing, inputTokens, outputTokens)) : 0,
    };
  }

  reservedUsd() {
    let total = 0;
    for (const value of this.reservations.values()) total += value;
    return total;
  }

  reserve(cost) {
    const amount = Math.max(0, Number(cost) || 0);
    if (this.limitUsd <= 0) return { ok: true, id: null };
    const spent = Number(this.data.cost_usd) || 0;
    const reserved = this.reservedUsd();
    if (spent + reserved + amount > this.limitUsd + 1e-9) {
      return {
        ok: false,
        message:
          `budget do model-proxy insuficiente (gasto ${spent.toFixed(4)} + reservado ` +
          `${reserved.toFixed(4)} + estimado ${amount.toFixed(4)} > limite ${this.limitUsd.toFixed(4)} USD); ` +
          `use o alias de downgrade`,
      };
    }
    const id = ++this.nextReservation;
    this.reservations.set(id, amount);
    return { ok: true, id };
  }

  release(id) {
    if (id !== null && id !== undefined) this.reservations.delete(id);
  }

  canSendWithinBudget() {
    if (this.limitUsd <= 0) return true;
    const spent = Number(this.data.cost_usd) || 0;
    const reserved = this.reservedUsd();
    if (spent >= this.limitUsd) return false;
    return spent + reserved <= this.limitUsd + 1e-9;
  }

  record({ alias, provider, model, input, output, status, endpoint, latencyMs, pricing }) {
    const inTokens = Number(input) || 0;
    const outTokens = Number(output) || 0;
    const candidatePricing =
      pricing !== undefined ? pricing : this.catalog.findPricing(provider, model);
    const effectivePricing = isPricingComplete(candidatePricing) ? candidatePricing : null;
    const cost = effectivePricing ? this.costFor(effectivePricing, inTokens, outTokens) : 0;
    if (!effectivePricing) {
      this.data.unpriced_requests = (this.data.unpriced_requests || 0) + 1;
      this.data.unpriced_input_tokens = (this.data.unpriced_input_tokens || 0) + inTokens;
      this.data.unpriced_output_tokens = (this.data.unpriced_output_tokens || 0) + outTokens;
    }
    this.data.requests += 1;
    this.data.input_tokens += inTokens;
    this.data.output_tokens += outTokens;
    this.data.cost_usd = Number((this.data.cost_usd + cost).toFixed(8));
    const aliasKey = alias || 'direct';
    if (!this.data.by_alias[aliasKey]) {
      this.data.by_alias[aliasKey] = { requests: 0, input_tokens: 0, output_tokens: 0, cost_usd: 0 };
    }
    const byAlias = this.data.by_alias[aliasKey];
    byAlias.requests += 1;
    byAlias.input_tokens += inTokens;
    byAlias.output_tokens += outTokens;
    byAlias.cost_usd = Number((byAlias.cost_usd + cost).toFixed(8));
    if (!this.data.by_provider[provider]) {
      this.data.by_provider[provider] = { requests: 0, input_tokens: 0, output_tokens: 0, cost_usd: 0 };
    }
    const byProvider = this.data.by_provider[provider];
    byProvider.requests += 1;
    byProvider.input_tokens += inTokens;
    byProvider.output_tokens += outTokens;
    byProvider.cost_usd = Number((byProvider.cost_usd + cost).toFixed(8));
    this.data.last_request = {
      alias: alias || '',
      provider,
      model,
      status: status || 0,
      endpoint: endpoint || '',
      latency_ms: latencyMs || 0,
      input_tokens: inTokens,
      output_tokens: outTokens,
      cost_usd: Number(cost.toFixed(8)),
      at: new Date().toISOString(),
    };
    this.data.updated_at = new Date().toISOString();
    try {
      writeJsonFile(this.file, this.data, 0o644);
    } catch (error) {
      log(`aviso: nao consegui persistir uso: ${error.message || error}`);
    }
  }

  budget() {
    const spent = Number(this.data.cost_usd) || 0;
    const reserved = this.reservedUsd();
    const exhausted = this.limitUsd > 0 && spent >= this.limitUsd;
    return {
      limit_usd: this.limitUsd,
      spent_usd: spent,
      reserved_usd: reserved,
      exhausted,
    };
  }

  snapshot() {
    const budget = this.budget();
    return {
      requests: this.data.requests || 0,
      input_tokens: this.data.input_tokens || 0,
      output_tokens: this.data.output_tokens || 0,
      cost_usd: Number(this.data.cost_usd) || 0,
      unpriced_requests: this.data.unpriced_requests || 0,
      unpriced_input_tokens: this.data.unpriced_input_tokens || 0,
      unpriced_output_tokens: this.data.unpriced_output_tokens || 0,
      budget_usd: budget.limit_usd,
      budget_reserved_usd: budget.reserved_usd,
      budget_exhausted: budget.exhausted,
      by_alias: this.data.by_alias || {},
      by_provider: this.data.by_provider || {},
      last_request: this.data.last_request || null,
      updated_at: this.data.updated_at || null,
    };
  }
}

// Fila FIFO com limite de RPM e concorrencia (serializa providers com limite).
// A fila e limitada por quantidade e bytes para evitar consumo ilimitado de
// memoria por requisicoes aguardando o rate limit; clientes desconectados sao
// removidos da fila via AbortSignal.
function createRateLimiter(rpm, maxConcurrent = Infinity, limits = {}) {
  const value = Number(rpm);
  const minInterval = Number.isFinite(value) && value > 0 ? 60000 / value : 0;
  const concurrency = Number.isFinite(maxConcurrent) && maxConcurrent > 0 ? maxConcurrent : Infinity;
  const maxQueue =
    Number.isFinite(Number(limits.maxQueue)) && Number(limits.maxQueue) >= 0
      ? Math.floor(Number(limits.maxQueue))
      : 32;
  const maxQueueBytes =
    Number.isFinite(Number(limits.maxQueueBytes)) && Number(limits.maxQueueBytes) >= 0
      ? Math.floor(Number(limits.maxQueueBytes))
      : 64 * 1024 * 1024;
  const queue = [];
  let queuedBytes = 0;
  let nextAt = 0;
  let active = 0;
  let timerScheduled = false;
  const cleanup = (item) => {
    if (item.onAbort && item.signal) {
      item.signal.removeEventListener('abort', item.onAbort);
    }
    item.onAbort = null;
  };
  const removeQueued = (item) => {
    if (item.cancelled) return;
    item.cancelled = true;
    const idx = queue.indexOf(item);
    if (idx >= 0) {
      queue.splice(idx, 1);
      queuedBytes -= item.bytes;
    }
    cleanup(item);
  };
  const pump = () => {
    while (queue.length && queue[0].cancelled) queue.shift();
    if (!queue.length || active >= concurrency) return;
    const wait = Math.max(0, nextAt - Date.now());
    if (wait > 0) {
      if (!timerScheduled) {
        timerScheduled = true;
        setTimeout(() => {
          timerScheduled = false;
          pump();
        }, wait);
      }
      return;
    }
    const item = queue.shift();
    queuedBytes -= item.bytes;
    cleanup(item);
    if (item.cancelled) {
      pump();
      return;
    }
    active += 1;
    if (minInterval > 0) nextAt = Date.now() + minInterval;
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      active -= 1;
      pump();
    };
    item.grant(release);
  };
  // acquire() ocupa um slot de concorrencia/RPM e devolve { release }; o slot
  // fica retido ate o chamador terminar de consumir a resposta upstream
  // (streaming incluso) e chamar release().
  const acquire = (options = {}) =>
    new Promise((resolve, reject) => {
      const signal = options.signal || null;
      const bytes = Math.max(0, Number(options.bytes) || 0);
      if (signal && signal.aborted) {
        const error = new Error('requisicao cancelada antes da fila');
        error.clientDisconnected = true;
        reject(error);
        return;
      }
      const canRunImmediately = queue.length === 0 && active < concurrency && Date.now() >= nextAt;
      if (!canRunImmediately && (queue.length >= maxQueue || queuedBytes + bytes > maxQueueBytes)) {
        const error = new Error(
          `fila cheia (${queue.length}/${maxQueue} requisicoes, ${queuedBytes + bytes}/${maxQueueBytes} bytes)`,
        );
        error.queueFull = true;
        reject(error);
        return;
      }
      const item = {
        bytes,
        cancelled: false,
        signal,
        onAbort: null,
        grant: (release) => resolve({ release }),
        reject,
      };
      if (signal) {
        item.onAbort = () => {
          removeQueued(item);
          const error = new Error('cliente desconectou enquanto aguardava a fila');
          error.clientDisconnected = true;
          reject(error);
        };
        signal.addEventListener('abort', item.onAbort, { once: true });
      }
      queue.push(item);
      queuedBytes += bytes;
      pump();
    });
  const limiter = (fn, options = {}) =>
    acquire(options).then(({ release }) => {
      let result;
      try {
        result = Promise.resolve().then(fn);
      } catch (error) {
        release();
        return Promise.reject(error);
      }
      return result.finally(release);
    });
  limiter.acquire = acquire;
  return limiter;
}

function upstreamRequest({ provider, key, endpoint, bodyBuffer, wantStream, timeoutMs, abortSignal }) {
  const url = new URL(`${provider.base_url}${endpoint}`);
  const lib = url.protocol === 'https:' ? https : http;
  const headers = {
    accept: wantStream ? 'text/event-stream' : 'application/json',
    'accept-encoding': 'identity',
    'content-type': 'application/json',
    'content-length': bodyBuffer.length,
    'user-agent': 'exodus-model-proxy/1',
    ...provider.headers,
    authorization: `Bearer ${key}`,
  };
  return new Promise((resolve, reject) => {
    const req = lib.request(
      {
        protocol: url.protocol,
        hostname: url.hostname,
        port: url.port || undefined,
        method: 'POST',
        path: `${url.pathname}${url.search}`,
        headers,
        servername: url.protocol === 'https:' ? url.hostname : undefined,
      },
      (res) => resolve({ req, res }),
    );
    if (abortSignal) {
      const onAbort = () => {
        const error = new Error('cliente desconectou');
        error.clientDisconnected = true;
        req.destroy(error);
      };
      if (abortSignal.aborted) onAbort();
      else {
        abortSignal.addEventListener('abort', onAbort, { once: true });
        req.on('close', () => abortSignal.removeEventListener('abort', onAbort));
      }
    }
    req.setTimeout(timeoutMs, () => req.destroy(new Error('upstream timeout')));
    req.on('error', reject);
    req.end(bodyBuffer);
  });
}

async function readResponseBody(res, maxBytes = MAX_COLLECT_BYTES) {
  const chunks = [];
  let total = 0;
  for await (const chunk of res) {
    total += chunk.length;
    if (total > maxBytes) {
      res.destroy();
      throw new Error('resposta do upstream excede o limite de buffer');
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

function copyResponseHeaders(headers) {
  const out = {};
  for (const [name, value] of Object.entries(headers || {})) {
    if (HOP_HEADERS.has(name.toLowerCase())) continue;
    out[name] = value;
  }
  return out;
}

function resolveTargets(store, catalog, requestedModel) {
  if (store.aliases[requestedModel]) {
    return {
      alias: requestedModel,
      targets: store.aliases[requestedModel].targets.map((target) => ({ ...target })),
    };
  }
  const slash = requestedModel.indexOf('/');
  if (slash > 0) {
    const provider = requestedModel.slice(0, slash);
    const model = requestedModel.slice(slash + 1);
    if (store.providers.has(provider) && model) {
      return { alias: null, targets: [{ provider, model }] };
    }
  }
  const models = catalog.data.models || [];
  const match = models.find((m) => m.id === requestedModel || `${m.provider}/${m.id}` === requestedModel);
  if (match) {
    return {
      alias: null,
      targets: [{ provider: match.provider, model: match.id }],
    };
  }
  return { alias: null, targets: [] };
}

function createModelProxy(options = {}) {
  const env = options.env || process.env;
  const dataDir = options.dataDir || env.MODEL_PROXY_DATA_DIR || DEFAULT_DATA_DIR;
  const configFile = options.configFile !== undefined
    ? options.configFile
    : env.MODEL_PROXY_CONFIG_FILE || '';
  const allowInsecure =
    options.allowInsecure !== undefined
      ? options.allowInsecure
      : env.MODEL_PROXY_ALLOW_INSECURE_HTTP === '1';
  const adminToken = options.adminToken !== undefined
    ? options.adminToken
    : env.MODEL_PROXY_ADMIN_TOKEN || '';
  const budgetUsd = options.budgetUsd !== undefined
    ? options.budgetUsd
    : env.MODEL_PROXY_BUDGET_USD || 0;
  const budgetAlias = String(options.budgetAlias ?? env.MODEL_PROXY_BUDGET_ALIAS ?? 'budget');
  const retryBaseMs = Number(options.retryBaseMs ?? env.MODEL_PROXY_RETRY_BASE_MS ?? 500);
  const maxAttempts = Math.max(1, Number(options.maxAttempts ?? env.MODEL_PROXY_MAX_ATTEMPTS ?? 2));
  const timeoutMs = Number(options.timeoutMs ?? env.MODEL_PROXY_UPSTREAM_TIMEOUT_MS ?? 120000);
  const syncSecs = Number(options.syncSecs ?? env.MODEL_PROXY_CATALOG_SYNC_SECS ?? 3600);
  const maxQueue = Number(options.maxQueue ?? env.MODEL_PROXY_MAX_QUEUE ?? 32);
  const maxQueueBytes = Number(
    options.maxQueueBytes ?? env.MODEL_PROXY_MAX_QUEUE_BYTES ?? 64 * 1024 * 1024,
  );
  const queueLimits = {
    maxQueue: Number.isFinite(maxQueue) && maxQueue >= 0 ? Math.floor(maxQueue) : 32,
    maxQueueBytes:
      Number.isFinite(maxQueueBytes) && maxQueueBytes >= 0
        ? Math.floor(maxQueueBytes)
        : 64 * 1024 * 1024,
  };

  fs.mkdirSync(dataDir, { recursive: true });
  const store = new Store({
    dataDir,
    configFile,
    config: options.config || null,
    env,
    allowInsecure,
  });
  const catalog = new Catalog({ store, dataDir, env, fetchImpl: options.fetchImpl });
  const usage = new UsageTracker({ dataDir, env, catalog, budgetUsd });

  let limiterCache = { version: -1, map: new Map() };
  const limiterFor = (provider) => {
    if (limiterCache.version !== store.version) {
      limiterCache = { version: store.version, map: new Map() };
    }
    let entry = limiterCache.map.get(provider.id);
    if (!entry) {
      entry = {
        rpm: provider.rate_limit_rpm,
        fn: createRateLimiter(
          provider.rate_limit_rpm,
          provider.max_concurrent || Infinity,
          queueLimits,
        ),
      };
      limiterCache.map.set(provider.id, entry);
    }
    return entry.fn;
  };

  const status = () => {
    const budgetActive = usage.budget().limit_usd > 0;
    const aliases = {};
    const unavailable = [];
    for (const [name, alias] of Object.entries(store.listAliases())) {
      const targets = alias.targets.map((target) => {
        const provider = store.providers.get(target.provider);
        const pricingConfigured = Boolean(usage.pricingFor(provider, target));
        const pricedOk = !budgetActive || name === budgetAlias || pricingConfigured;
        const available = Boolean(provider && provider.enabled && store.hasKey(provider) && pricedOk);
        return {
          provider: target.provider,
          model: target.model,
          wire: target.wire || (provider ? provider.wire : null),
          ...(target.effort ? { effort: target.effort } : {}),
          ...(target.pricing ? { pricing: target.pricing } : {}),
          pricing_configured: pricingConfigured,
          available,
        };
      });
      const available = targets.some((target) => target.available);
      aliases[name] = { targets, available };
      if (!available) unavailable.push(name);
    }
    return {
      status: 'ok',
      version: VERSION,
      providers: store.listProviders(),
      aliases,
      unavailable_aliases: unavailable.sort(),
      catalog: catalog.snapshot(),
      budget: { ...usage.budget(), alias: budgetAlias },
      usage: usage.snapshot(),
    };
  };

  const triggerSync = () => {
    setImmediate(() => {
      catalog.sync().catch((error) => log(`sync de catalogo falhou: ${error.message || error}`));
    });
  };

  const handleAdmin = async (req, res, pathname, body) => {
    if (!adminToken) {
      apiError(res, 503, 'MODEL_PROXY_ADMIN_TOKEN nao configurado; API admin desabilitada');
      return;
    }
    const presented = req.headers.authorization || '';
    if (!safeEqual(presented, `Bearer ${adminToken}`)) {
      apiError(res, 401, 'token admin invalido');
      return;
    }
    const method = req.method || 'GET';
    if (pathname === '/admin/status' && method === 'GET') {
      sendJson(res, 200, status());
      return;
    }
    if (pathname === '/admin/providers' && method === 'GET') {
      sendJson(res, 200, { providers: store.listProviders() });
      return;
    }
    if (pathname === '/admin/providers' && method === 'POST') {
      try {
        const provider = store.upsertProvider(body);
        triggerSync();
        sendJson(res, 201, { provider: store.providerSnapshot(provider), sync_scheduled: true });
      } catch (error) {
        apiError(res, error.status || 400, error.message);
      }
      return;
    }
    const providerMatch = pathname.match(/^\/admin\/providers\/([a-z0-9][a-z0-9._-]{0,63})$/);
    if (providerMatch && method === 'PUT') {
      try {
        const provider = store.upsertProvider(body, providerMatch[1]);
        triggerSync();
        sendJson(res, 200, { provider: store.providerSnapshot(provider), sync_scheduled: true });
      } catch (error) {
        apiError(res, error.status || 400, error.message);
      }
      return;
    }
    if (providerMatch && method === 'DELETE') {
      try {
        store.deleteProvider(providerMatch[1]);
        sendJson(res, 200, { status: 'deleted', id: providerMatch[1] });
      } catch (error) {
        apiError(res, error.status || 400, error.message);
      }
      return;
    }
    if (pathname === '/admin/aliases' && method === 'GET') {
      sendJson(res, 200, { aliases: store.listAliases() });
      return;
    }
    if (pathname === '/admin/aliases' && method === 'POST') {
      try {
        if (!isPlainObject(body)) throw new Error('corpo deve ser objeto {name, targets}');
        const alias = store.setAlias(body.name, body);
        sendJson(res, 201, { alias });
      } catch (error) {
        apiError(res, error.status || 400, error.message);
      }
      return;
    }
    const aliasMatch = pathname.match(/^\/admin\/aliases\/([a-z0-9][a-z0-9._-]{0,63})$/);
    if (aliasMatch && method === 'PUT') {
      try {
        const alias = store.setAlias(aliasMatch[1], body);
        sendJson(res, 200, { alias });
      } catch (error) {
        apiError(res, error.status || 400, error.message);
      }
      return;
    }
    if (aliasMatch && method === 'DELETE') {
      try {
        store.deleteAlias(aliasMatch[1]);
        sendJson(res, 200, { status: 'deleted', name: aliasMatch[1] });
      } catch (error) {
        apiError(res, error.status || 400, error.message);
      }
      return;
    }
    if (pathname === '/admin/sync-catalog' && method === 'POST') {
      try {
        const summary = await catalog.sync();
        sendJson(res, 200, { status: 'synced', ...summary });
      } catch (error) {
        apiError(res, 502, `falha ao sincronizar catalogo: ${error.message || error}`);
      }
      return;
    }
    if (pathname === '/admin/catalog' && method === 'GET') {
      sendJson(res, 200, catalog.snapshot());
      return;
    }
    if (pathname === '/admin/usage' && method === 'GET') {
      sendJson(res, 200, usage.snapshot());
      return;
    }
    apiError(res, 404, `endpoint admin nao encontrado: ${method} ${pathname}`);
  };

  const handleProxy = async (req, res, pathname, rawBody) => {
    let body;
    try {
      body = JSON.parse(rawBody.toString('utf8') || '{}');
    } catch {
      apiError(res, 400, 'JSON invalido no corpo');
      return;
    }
    if (!isPlainObject(body)) {
      apiError(res, 400, 'corpo deve ser objeto JSON');
      return;
    }
    const requestedModel = typeof body.model === 'string' ? body.model.trim() : '';
    if (!requestedModel) {
      apiError(res, 400, 'campo model e obrigatorio');
      return;
    }
    const resolved = resolveTargets(store, catalog, requestedModel);
    if (!resolved.targets.length) {
      apiError(res, 404, `modelo/alias nao encontrado: ${requestedModel}`);
      return;
    }
    // Budget esgotado: bloqueia aliases caros e permite apenas o alias de
    // downgrade configurado (o rule engine escolhe esse alias ao detectar
    // budget_exhausted; clientes manuais recebem 402 explicando o motivo).
    const budgetState = usage.budget();
    const enforceBudget = budgetState.limit_usd > 0 && requestedModel !== budgetAlias;
    if (enforceBudget && budgetState.exhausted) {
      apiError(
        res,
        402,
        `budget do model-proxy esgotado (${budgetState.spent_usd.toFixed(4)}/${budgetState.limit_usd.toFixed(4)} USD); use o alias ${budgetAlias}`,
        'budget_exhausted',
      );
      return;
    }
    const endpoint = pathname; // /v1/chat/completions ou /v1/responses
    const started = Date.now();
    let lastError = 'nenhum target disponivel';
    let lastErrorType = 'proxy_error';
    const clientAbort = new AbortController();
    let clientDisconnected = false;
    res.on('close', () => {
      if (!res.writableEnded) {
        clientDisconnected = true;
        clientAbort.abort();
      }
    });
    const recordEstimate = (provider, target, status, pricing, estimate) => {
      usage.record({
        alias: resolved.alias,
        provider: provider.id,
        model: target.model,
        input: estimate.inputTokens,
        output: estimate.outputTokens,
        status,
        endpoint,
        latencyMs: Date.now() - started,
        pricing,
      });
    };

    targetLoop: for (let targetIndex = 0; targetIndex < resolved.targets.length; targetIndex += 1) {
      if (clientDisconnected) return;
      const target = resolved.targets[targetIndex];
      const provider = store.providers.get(target.provider);
      if (!provider || !provider.enabled) {
        lastError = `provider indisponivel: ${target.provider}`;
        continue;
      }
      const key = store.keyFor(provider);
      if (!key) {
        lastError = `provider ${provider.id} sem chave configurada`;
        continue;
      }
      const pricing = usage.pricingFor(provider, target);
      if (enforceBudget && !pricing) {
        lastError =
          `target ${provider.id}/${target.model} sem pricing configurado ` +
          `(obrigatorio com budget ativo; configure provider.pricing, target.pricing ou pricing no catalogo)`;
        lastErrorType = 'pricing_missing';
        continue;
      }
      const budgetEstimate = usage.estimateRequest(pricing, body);
      const estimatedCost = enforceBudget ? budgetEstimate.cost : 0;
      const wire = target.wire || (provider.wire === 'auto' ? 'chat' : provider.wire) || 'chat';
      const clientModel = requestedModel;
      const hasNext = targetIndex < resolved.targets.length - 1;

      // Monta a requisicao upstream conforme endpoint do cliente x wire do target.
      let upstreamEndpoint;
      let upstreamBody;
      let mode;
      if (endpoint === '/v1/chat/completions') {
        if (wire === 'responses') {
          upstreamEndpoint = '/responses';
          const chat = { ...body, model: target.model };
          if (target.effort && !chat.reasoning_effort) chat.reasoning_effort = target.effort;
          upstreamBody = translate.chatToResponses(chat);
          upstreamBody.stream = true; // providers responses-only costumam exigir streaming
          mode = body.stream === true ? 'translate-chat-stream' : 'translate-chat-collect';
        } else {
          upstreamEndpoint = '/chat/completions';
          const chat = { ...body, model: target.model };
          if (target.effort && !chat.reasoning_effort) chat.reasoning_effort = target.effort;
          if (enforceBudget && chat.stream === true) {
            // Providers OpenAI-compatible normalmente so enviam usage no
            // streaming quando include_usage esta habilitado.
            chat.stream_options = isPlainObject(chat.stream_options)
              ? { ...chat.stream_options, include_usage: true }
              : { include_usage: true };
          }
          upstreamBody = chat;
          mode = body.stream === true ? 'chat-stream' : 'chat-json';
        }
      } else {
        if (wire === 'responses') {
          upstreamEndpoint = '/responses';
          const resp = { ...body, model: target.model };
          if (target.effort && !isPlainObject(resp.reasoning)) resp.reasoning = { effort: target.effort };
          upstreamBody = resp;
          mode = body.stream === true ? 'responses-stream' : 'responses-json';
        } else {
          upstreamEndpoint = '/chat/completions';
          const chat = translate.responsesToChat({ ...body, model: target.model });
          if (target.effort && !chat.reasoning_effort) chat.reasoning_effort = target.effort;
          upstreamBody = chat;
          mode = 'reverse-chat-json';
        }
      }
      const bodyBuffer = Buffer.from(JSON.stringify(upstreamBody));
      const wantStreamUpstream =
        mode === 'chat-stream' ||
        mode === 'responses-stream' ||
        mode === 'translate-chat-stream' ||
        mode === 'translate-chat-collect';

      let attempt = 0;
      let attempted = false;
      while (attempt < maxAttempts) {
        if (clientDisconnected) return;
        attempt += 1;
        let reservationId = null;
        if (enforceBudget) {
          const reserved = usage.reserve(estimatedCost);
          if (!reserved.ok) {
            apiError(res, 402, reserved.message, 'budget_exhausted');
            return;
          }
          reservationId = reserved.id;
        }
        let slot;
        try {
          slot = await limiterFor(provider).acquire({
            bytes: bodyBuffer.length,
            signal: clientAbort.signal,
          });
        } catch (error) {
          usage.release(reservationId);
          if ((error && error.clientDisconnected) || clientDisconnected) return;
          if (error && error.queueFull) {
            lastError = `fila do provider ${provider.id} cheia: ${error.message}`;
            lastErrorType = 'queue_full';
            attempted = true;
            break;
          }
          lastError = `falha de rede em ${provider.id}: ${error.message || error}`;
          lastErrorType = 'proxy_error';
          attempted = true;
          if (attempt < maxAttempts) {
            await new Promise((r) => setTimeout(r, retryBaseMs * 2 ** (attempt - 1)));
            continue;
          }
          break;
        }
        try {
          if (clientDisconnected) return;
          // Revalida o budget depois da fila do rate limiter: reservas de
          // chamadas concorrentes/anteriores podem ter esgotado o limite
          // enquanto esta chamada esperava.
          if (enforceBudget && !usage.canSendWithinBudget()) {
            usage.release(reservationId);
            apiError(
              res,
              402,
              `budget do model-proxy esgotado durante a fila (limite ${budgetState.limit_usd.toFixed(4)} USD); use o alias ${budgetAlias}`,
              'budget_exhausted',
            );
            return;
          }
          let upstream;
          try {
            upstream = await upstreamRequest({
              provider,
              key,
              endpoint: upstreamEndpoint,
              bodyBuffer,
              wantStream: wantStreamUpstream,
              timeoutMs,
              abortSignal: clientAbort.signal,
            });
          } catch (error) {
            const clientGone = (error && error.clientDisconnected) || clientDisconnected;
            if (clientGone) {
              usage.release(reservationId);
              // O cliente sumiu: a requisicao chegou a ser iniciada no
              // provider; contabiliza a estimativa conservadora da reserva.
              recordEstimate(provider, target, 499, pricing, budgetEstimate);
              return;
            }
            if (!isPreConnectError(error)) {
              // Falha ambigua de transporte (timeout/reset apos o envio do
              // corpo): o provider pode ter processado e cobrado. Contabiliza
              // a estimativa conservadora e encerra a requisicao sem retry e
              // sem fallback para evitar cobranca/execucao duplicada.
              usage.release(reservationId);
              recordEstimate(provider, target, 502, pricing, budgetEstimate);
              lastError = `falha de transporte ambigua em ${provider.id}: ${error.message || error}`;
              lastErrorType = 'proxy_error';
              attempted = true;
              log(lastError);
              if (!res.headersSent) apiError(res, 502, lastError, 'upstream_error');
              return;
            }
            usage.release(reservationId);
            lastError = `falha de rede em ${provider.id}: ${error.message || error}`;
            lastErrorType = 'proxy_error';
            attempted = true;
            if (attempt < maxAttempts) {
              slot.release();
              slot = null;
              await new Promise((r) => setTimeout(r, retryBaseMs * 2 ** (attempt - 1)));
              continue;
            }
            break;
          }
          const upstreamRes = upstream.res;
          const statusCode = upstreamRes.statusCode || 502;
          if (statusCode >= 200 && statusCode < 300) {
            const usageParser = createSseUsageParser();
            const recordAndFinish = (input, output) => {
              let inTokens = Number(input) || 0;
              let outTokens = Number(output) || 0;
              if (enforceBudget) {
                // Sem dados de uso do provider, cobra a estimativa reservada
                // para nao liberar budget de uma chamada que pode ter custado.
                if (inTokens <= 0) inTokens = budgetEstimate.inputTokens;
                if (outTokens <= 0) outTokens = budgetEstimate.outputTokens;
              }
              usage.record({
                alias: resolved.alias,
                provider: provider.id,
                model: target.model,
                input: inTokens,
                output: outTokens,
                status: statusCode,
                endpoint,
                latencyMs: Date.now() - started,
                pricing,
              });
              usage.release(reservationId);
            };
            try {
              if (mode === 'translate-chat-stream' || mode === 'translate-chat-collect') {
                const modelName = clientModel || target.model;
                const responseHeaders = copyResponseHeaders(upstreamRes.headers);
                if (mode === 'translate-chat-stream') {
                  delete responseHeaders['content-length'];
                  responseHeaders['content-type'] = 'text/event-stream';
                  res.writeHead(200, responseHeaders);
                  const transformer = translate.makeSseTransformer(modelName);
                  let sseBuf = '';
                  for await (const chunk of upstreamRes) {
                    usageParser.feed(chunk);
                    sseBuf += chunk.toString('utf8');
                    let sep;
                    while ((sep = nextSseEventSeparator(sseBuf))) {
                      const rawEvent = sseBuf.slice(0, sep.index);
                      sseBuf = sseBuf.slice(sep.index + sep.length);
                      const dataLines = rawEvent.split(/\r?\n/).filter((l) => l.startsWith('data:'));
                      if (!dataLines.length) continue;
                      const dataStr = dataLines.map((l) => l.slice(5).trim()).join('\n');
                      if (!dataStr || dataStr === '[DONE]') continue;
                      let event;
                      try {
                        event = JSON.parse(dataStr);
                      } catch {
                        continue;
                      }
                      const out = transformer.feed(event);
                      if (out) res.write(out);
                    }
                  }
                  if (!res.writableEnded) res.end();
                  const u = usageParser.result();
                  recordAndFinish(u.input, u.output);
                } else {
                  const collector = translate.makeCollector(modelName);
                  let sseBuf = '';
                  for await (const chunk of upstreamRes) {
                    usageParser.feed(chunk);
                    sseBuf += chunk.toString('utf8');
                    let sep;
                    while ((sep = nextSseEventSeparator(sseBuf))) {
                      const rawEvent = sseBuf.slice(0, sep.index);
                      sseBuf = sseBuf.slice(sep.index + sep.length);
                      const dataLines = rawEvent.split(/\r?\n/).filter((l) => l.startsWith('data:'));
                      if (!dataLines.length) continue;
                      const dataStr = dataLines.map((l) => l.slice(5).trim()).join('\n');
                      if (!dataStr || dataStr === '[DONE]') continue;
                      let event;
                      try {
                        event = JSON.parse(dataStr);
                      } catch {
                        continue;
                      }
                      collector.feed(event);
                    }
                  }
                  const finished = collector.finish();
                  const u = usageParser.result();
                  const chatUsage = finished.usage;
                  recordAndFinish(
                    u.input || (chatUsage ? chatUsage.prompt_tokens : 0),
                    u.output || (chatUsage ? chatUsage.completion_tokens : 0),
                  );
                  sendJson(res, 200, finished);
                }
              } else if (mode === 'responses-stream' || mode === 'chat-stream') {
                const responseHeaders = copyResponseHeaders(upstreamRes.headers);
                delete responseHeaders['content-length'];
                if (!responseHeaders['content-type']) {
                  responseHeaders['content-type'] = 'text/event-stream';
                }
                res.writeHead(200, responseHeaders);
                for await (const chunk of upstreamRes) {
                  usageParser.feed(chunk);
                  res.write(chunk);
                }
                if (!res.writableEnded) res.end();
                const u = usageParser.result();
                recordAndFinish(u.input, u.output);
              } else if (mode === 'responses-json' || mode === 'chat-json') {
                const buf = await readResponseBody(upstreamRes);
                const parsed = JSON.parse(buf.toString('utf8') || '{}');
                const u = normalizeUsage(parsed.usage) || { input: 0, output: 0 };
                recordAndFinish(u.input, u.output);
                const responseHeaders = copyResponseHeaders(upstreamRes.headers);
                responseHeaders['content-length'] = buf.length;
                if (!responseHeaders['content-type']) responseHeaders['content-type'] = 'application/json';
                res.writeHead(200, responseHeaders);
                res.end(buf);
              } else if (mode === 'reverse-chat-json') {
                const buf = await readResponseBody(upstreamRes);
                const chat = JSON.parse(buf.toString('utf8') || '{}');
                const u = normalizeUsage(chat.usage) || { input: 0, output: 0 };
                recordAndFinish(u.input, u.output);
                const response = translate.chatCompletionToResponse(chat, clientModel || target.model);
                if (body.stream === true) {
                  const payload = translate.responseToSse(response);
                  res.writeHead(200, {
                    'content-type': 'text/event-stream',
                    'cache-control': 'no-store',
                  });
                  res.end(payload);
                } else {
                  sendJson(res, 200, response);
                }
              }
            } catch (error) {
              // Qualquer falha apos receber 2xx do upstream (inclusive antes
              // dos headers do cliente, ex. translate-chat-collect) pode ter
              // consumo cobrado pelo provider; contabiliza uso parcial ou a
              // estimativa conservadora da reserva.
              const partial = usageParser.result();
              if (partial.input > 0 || partial.output > 0) {
                recordAndFinish(partial.input, partial.output);
              } else {
                recordAndFinish(budgetEstimate.inputTokens, budgetEstimate.outputTokens);
              }
              usage.release(reservationId);
              if (clientDisconnected) return;
              if (!res.headersSent) {
                lastError = `erro ao processar resposta de ${provider.id}: ${error.message || error}`;
              } else {
                try {
                  res.destroy();
                } catch {}
                lastError = `stream interrompido de ${provider.id}: ${error.message || error}`;
              }
              if (hasNext && !res.headersSent) continue targetLoop;
              if (!res.headersSent) apiError(res, 502, lastError, 'upstream_error');
              return;
            }
            usage.release(reservationId);
            return;
          }

          // Resposta de erro do upstream: retry no mesmo target ou fallback.
          attempted = true;
          let errorBuf;
          try {
            errorBuf = await readResponseBody(upstreamRes, 1024 * 1024);
          } catch {
            errorBuf = Buffer.alloc(0);
          }
          usage.release(reservationId);
          const errorText = errorBuf.toString('utf8');
          lastError = `HTTP ${statusCode} de ${provider.id}: ${errorText.slice(0, 300)}`;
          lastErrorType = 'proxy_error';
          if (RETRYABLE_SAME_TARGET.has(statusCode) && attempt < maxAttempts) {
            const retryAfter = Number(upstreamRes.headers['retry-after']);
            const delay = Number.isFinite(retryAfter) && retryAfter > 0
              ? Math.min(retryAfter * 1000, 10000)
              : retryBaseMs * 2 ** (attempt - 1);
            slot.release();
            slot = null;
            await new Promise((r) => setTimeout(r, delay));
            continue;
          }
          if (FALLBACK_STATUSES.has(statusCode) && hasNext) {
            break;
          }
          // Erro final para o cliente (sem expor chave; corpo do upstream e seguro).
          usage.record({
            alias: resolved.alias,
            provider: provider.id,
            model: target.model,
            input: 0,
            output: 0,
            status: statusCode,
            endpoint,
            latencyMs: Date.now() - started,
            pricing,
          });
          if (!res.headersSent) {
            const headers = copyResponseHeaders(upstreamRes.headers);
            const contentType = headers['content-type'];
            res.writeHead(statusCode, contentType ? { 'content-type': contentType } : { 'content-type': 'application/json' });
            if (contentType && contentType.includes('application/json') && errorText) {
              res.end(errorText);
            } else {
              let payload = errorText;
              try {
                JSON.parse(errorText);
              } catch {
                payload = JSON.stringify({
                  error: { message: `upstream ${provider.id} retornou HTTP ${statusCode}`, type: 'upstream_error' },
                });
              }
              res.end(payload);
            }
          }
          return;
        } finally {
          if (slot) slot.release();
        }
      }
      if (attempted) {
        log(lastError);
      }
    }
    const budget = usage.budget();
    if (budget.exhausted) {
      apiError(
        res,
        402,
        `${lastError} (budget do model-proxy esgotado)`,
        'budget_exhausted',
      );
      return;
    }
    if (lastErrorType === 'pricing_missing') {
      apiError(res, 402, lastError, 'pricing_missing');
      return;
    }
    if (lastErrorType === 'queue_full') {
      apiError(res, 429, lastError, 'queue_full');
      return;
    }
    apiError(res, 503, lastError, 'proxy_error');
  };

  const server = http.createServer(async (req, res) => {
    const method = req.method || 'GET';
    let parsed;
    try {
      parsed = new URL(req.url || '/', 'http://localhost');
    } catch {
      apiError(res, 400, 'URL invalida');
      return;
    }
    const pathname = parsed.pathname;
    if (pathname === '/health' && method === 'GET') {
      const catalogStatus = catalog.snapshot();
      sendJson(res, 200, {
        status: 'ok',
        version: VERSION,
        providers: store.providers.size,
        aliases: Object.keys(store.aliases).length,
        catalog_updated_at: catalogStatus.updated_at,
      });
      return;
    }
    if (pathname === '/v1/models' && (method === 'GET' || method === 'HEAD')) {
      const budgetActive = usage.budget().limit_usd > 0;
      const aliases = Object.entries(store.listAliases()).map(([name, alias]) => {
        const targets = alias.targets.map((target) => {
          const provider = store.providers.get(target.provider);
          const pricingConfigured = Boolean(usage.pricingFor(provider, target));
          const pricedOk = !budgetActive || name === budgetAlias || pricingConfigured;
          return {
            provider: target.provider,
            model: target.model,
            pricing_configured: pricingConfigured,
            available: Boolean(provider && provider.enabled && store.hasKey(provider) && pricedOk),
          };
        });
        return {
          id: name,
          object: 'model',
          created: 0,
          owned_by: 'alias',
          type: 'alias',
          targets,
        };
      });
      const models = [...aliases, ...catalog.listModels()];
      if (method === 'HEAD') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end();
      } else {
        sendJson(res, 200, { object: 'list', data: models });
      }
      return;
    }
    if (pathname.startsWith('/admin/')) {
      let body = null;
      if (method !== 'GET' && method !== 'HEAD' && method !== 'DELETE') {
        try {
          const raw = await readBody(req);
          body = raw.length ? JSON.parse(raw.toString('utf8')) : {};
        } catch (error) {
          apiError(res, 400, `corpo invalido: ${error.message || error}`);
          return;
        }
      }
      await handleAdmin(req, res, pathname, body);
      return;
    }
    if (
      (pathname === '/v1/chat/completions' || pathname === '/v1/responses') &&
      method === 'POST'
    ) {
      let raw;
      try {
        raw = await readBody(req);
      } catch (error) {
        apiError(res, 413, error.message || 'corpo muito grande');
        return;
      }
      await handleProxy(req, res, pathname, raw);
      return;
    }
    apiError(res, 404, `endpoint nao encontrado: ${method} ${pathname}`);
  });

  let timer = null;
  if (syncSecs > 0) {
    timer = setInterval(() => {
      catalog.sync().catch((error) => log(`sync periodico falhou: ${error.message || error}`));
    }, Math.max(1, syncSecs) * 1000);
    timer.unref?.();
  }
  triggerSync();

  return {
    server,
    store,
    catalog,
    usage,
    status,
    close: () =>
      new Promise((resolve) => {
        if (timer) clearInterval(timer);
        server.close(() => resolve());
      }),
  };
}

function readBody(req, limit = MAX_BODY_BYTES) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    req.on('data', (chunk) => {
      total += chunk.length;
      if (total > limit) {
        reject(new Error('corpo excede o limite permitido'));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => resolve(Buffer.concat(chunks)));
    req.on('error', reject);
  });
}

function start() {
  const env = process.env;
  const port = Number(env.MODEL_PROXY_PORT || DEFAULT_PORT);
  const bind = env.MODEL_PROXY_BIND || DEFAULT_BIND;
  if (!Number.isInteger(port) || port <= 0 || port > 65535) {
    log('MODEL_PROXY_PORT invalido');
    process.exit(2);
  }
  let proxy;
  try {
    proxy = createModelProxy({ env });
  } catch (error) {
    log(`falha ao iniciar: ${error.message || error}`);
    process.exit(2);
  }
  proxy.server.on('clientError', (_error, socket) => {
    try {
      socket.destroy();
    } catch {}
  });
  proxy.server.listen(port, bind, () => {
    log(`escutando em ${bind}:${port} (providers=${proxy.store.providers.size} aliases=${Object.keys(proxy.store.aliases).length})`);
  });
  const shutdown = () => {
    proxy.close().finally(() => process.exit(0));
    setTimeout(() => process.exit(0), 3000).unref();
  };
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
}

if (require.main === module) {
  start();
}

module.exports = {
  createModelProxy,
  createRateLimiter,
  validateBaseUrl,
  normalizeProvider,
  normalizeAlias,
  normalizeCatalogModel,
  Store,
  Catalog,
  UsageTracker,
};
