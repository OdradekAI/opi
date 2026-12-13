import assert from 'node:assert/strict';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [snapshot, command, input] = process.argv.slice(2);
const load = (name) => import(pathToFileURL(join(resolve(snapshot), 'packages/telemetry/dist', name)).href);
const { InMemoryTelemetryContext, NOOP_TELEMETRY_CONTEXT } = await load('index.js');
const { renderTrace } = await load('render.js');
const scope = 'pi-memory-scope', span = 'pi-memory-span', trace = 'pi-memory-trace';
const spanId = (carrier) => `${carrier[scope]}:${carrier[span]}`;

async function extract(carrier) {
  const receiver = new InMemoryTelemetryContext();
  const parent = receiver.extract(carrier);
  const echo = receiver.inject(parent);
  let child;
  await parent.startSpan({ name: 'receiver' }, (current) => { child = receiver.inject(current); });
  const recorded = await receiver.getTrace(carrier[trace]);
  return {
    carrier_retained: Object.keys(echo).length === Object.keys(carrier).length
      && Object.entries(carrier).every(([key, value]) => echo[key] === value),
    trace_retained: recorded.traceId === carrier[trace],
    parent_retained: recorded.spans[0].parentId === spanId(carrier),
    foreign_parent_not_local: receiver.getSpans()[0].parentId === null,
    child_scope_is_local: child[scope] !== carrier[scope],
  };
}

async function observe() {
  const sender = new InMemoryTelemetryContext();
  let callerContext, callerCarrier;
  await sender.startSpan({ name: 'caller' }, (current) => {
    callerContext = current;
    callerCarrier = sender.inject(current);
  });
  const receiver = new InMemoryTelemetryContext();
  let cacheContext, cacheCarrier;
  await receiver.startSpan({ name: 'cache' }, (current) => {
    cacheContext = current;
    cacheCarrier = receiver.inject(current);
  });
  const wire = JSON.parse(JSON.stringify(callerCarrier));
  const remote = receiver.extract(wire);
  wire[span] = 'changed-after-extract';
  assert.deepEqual(receiver.inject(remote), callerCarrier);
  const unknown = receiver.extract({ unknown: 'format' });
  let whileOpen, providerCarrier, holdProvider;
  await remote.startSpan({
    name: 'provider', attributes: { route: 'fixture' },
    links: [{ context: cacheContext, attributes: { reason: 'reuse' } }, { context: unknown }],
  }, async (current) => {
    holdProvider = current;
    providerCarrier = receiver.inject(current);
    current.addLink({ context: remote, attributes: { reason: 'request' } });
    current.addEvent('payload\nready', { 'key\u007f': 'a\nb' });
    current.setStatus({ status: 'error', error: { name: 'HTTP\u001b', message: '503\nthrottled' } });
    await current.startSpan({ name: 'parse', attributes: { parsed: true } }, () => {});
    whileOpen = (await receiver.getTrace(callerCarrier[trace])).spans.map(({ name }) => name);
  });
  holdProvider.addLink({ context: holdProvider });
  holdProvider.addEvent('late');
  const stored = await receiver.getTrace(callerCarrier[trace]);
  const provider = stored.spans.find(({ name }) => name === 'provider');
  const parse = stored.spans.find(({ name }) => name === 'parse');
  const records = receiver.getSpans();
  const targets = [[cacheCarrier, 'cache'], [callerCarrier, 'caller']];
  const propagation = {
    carrier_keys: Object.keys(callerCarrier).sort(),
    settled_target_injection: sender.inject(callerContext)[span] === callerCarrier[span],
    detached_extraction: true,
    unknown_is_root: unknown === receiver,
    noop_is_root: NOOP_TELEMETRY_CONTEXT.propagation.inject(NOOP_TELEMETRY_CONTEXT) === undefined,
    trace_inherited: stored.traceId === callerCarrier[trace] && providerCarrier[trace] === callerCarrier[trace],
    foreign_parent: provider.parentId === spanId(callerCarrier) && records[1].parentId === null
      && JSON.stringify(records[1].parentContext) === JSON.stringify(callerCarrier),
    local_parent: parse.parentId === spanId(providerCarrier) && records[2].parentId === records[1].id,
    links: provider.links.map(({ traceId, spanId: id, attributes }) => ({
      target: targets.find(([carrier]) => spanId(carrier) === id && carrier[trace] === traceId)[1],
      attributes,
    })),
  };
  const query = await observeQueries(receiver, stored, whileOpen);
  const render = observeRender(stored, await sender.getTrace(callerCarrier[trace]), await receiver.getTrace(cacheCarrier[trace]));
  return { propagation, query, render };
}

async function observeQueries(receiver, stored, whileOpen) {
  const start = stored.spans[0].startedMs;
  const query = { name: 'provider', attributes: { parsed: true }, errors: true, startMin: start, startMax: start };
  const matches = (await receiver.findTraces(query)).traces;
  const names = matches[0].spans.map(({ name }) => name);
  matches[0].spans[0].attributes.route = 'changed';
  matches[0].spans[0].links[0].attributes.reason = 'changed';
  const excluded = async (params) => (await receiver.findTraces({ ...query, ...params })).traces.length === 0;
  const page1 = await receiver.findTraces({ limit: 1 });
  const page2 = await receiver.findTraces({ limit: 1, cursor: page1.cursor });
  const counter = receiver.counter('calls', { unit: 'call' });
  counter.add(2, { retry: true });
  counter.add(3);
  receiver.counter('other').add(9, { retry: true });
  const measurements = await receiver.findMetrics({ name: 'calls' });
  const interval = measurements[0].intervalMs;
  const exact = await receiver.findMetrics({ name: 'calls', startMin: interval, startMax: interval, attributes: { retry: true } });
  return {
    while_parent_open: whileOpen,
    matched_span_names: names,
    error_count: (await receiver.findTraces({ errors: true })).traces.length,
    split_attributes_excluded: await excluded({ attributes: { route: 'fixture', parsed: true } }),
    wrong_type_excluded: await excluded({ attributes: { parsed: 'true' } }),
    exclusive_start_excluded: await excluded({ attributes: {}, startMin: start + 1, startMax: undefined }),
    snapshot_detached: JSON.stringify(await receiver.getTrace(stored.traceId)) === JSON.stringify(stored),
    missing_trace: (await receiver.getTrace('does-not-exist')) === undefined,
    paginated: [page1.traces[0].spans[0].name, page2.traces[0].spans[0].name].sort(),
    page2_is_final: Boolean(page1.cursor) && page2.cursor === undefined,
    metric_rows: measurements.map(({ intervalMs, ...row }) => ({
      ...row, epoch_interval: intervalMs > 0 && intervalMs % 10_000 === 0,
    })),
    metric_exact_interval: exact.map(({ sum }) => sum),
    metric_outside_interval: (await receiver.findMetrics({ name: 'calls', startMin: interval + 1, attributes: { retry: true } })).length === 0,
  };
}

function observeRender(receiver, sender, cache) {
  const spans = [...receiver.spans, ...sender.spans, ...cache.spans];
  const actualTiming = spans.every((span) => span.startedMs > 0 && span.endedMs >= span.startedMs
    && span.events.every(({ timeMs }) => timeMs >= 0 && timeMs <= span.endedMs - span.startedMs + 0.001));
  const labels = new Map(spans.map(({ id, name }) => [id, name]));
  const traceLabels = new Map([[receiver.traceId, 'request'], [cache.traceId, 'cache']]);
  const starts = { caller: 1_000, cache: 1_001, provider: 1_002, parse: 1_003 };
  const stable = spans.map((row) => ({
    ...row, id: labels.get(row.id), parentId: labels.get(row.parentId),
    startedMs: starts[row.name], endedMs: starts[row.name] + 1.125,
    events: row.events.map((event) => ({ ...event, timeMs: 0.25 })),
    links: row.links.map((link) => ({ ...link, traceId: traceLabels.get(link.traceId), spanId: labels.get(link.spanId) })),
  }));
  const local = stable.filter(({ name }) => name === 'provider' || name === 'parse');
  const ordered = { ...stable.find(({ name }) => name === 'cache'), attributes: { z: 2, a: 1 } };
  return {
    actual_timing: actualTiming, merged: renderTrace(stable.reverse()), receiver_only: renderTrace(local),
    attribute_order: renderTrace([ordered]),
  };
}

let result;
switch (command) {
  case 'observations': result = await observe(); break;
  case 'carrier': {
    const sender = new InMemoryTelemetryContext();
    await sender.startSpan({ name: 'sender' }, (current) => { result = sender.inject(current); });
    break;
  }
  case 'extract': result = await extract(JSON.parse(input)); break;
  default: throw new Error('expected observations, carrier or extract <carrier JSON>');
}
process.stdout.write(JSON.stringify(result));
