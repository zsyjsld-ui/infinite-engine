import { AdaptiveTransport, NativeClient, targetRadius } from './client.mjs';
import { SessionPool, watchSocket } from './session.mjs';
import { SpriteView, prepareScene } from './renderer.mjs';
import { RuntimeLog } from './runtime-log.mjs';
import { incidentSummary } from './incidents.mjs';
import { attachHealth } from './health-panel.mjs';
import { FramePacer, personalCombat, playing, startFrameLoop, watchFrameInput } from './frame-pacing.mjs';
import { inputPoint, viewMove } from './ground-view.mjs';
import { selectConnectedShorelineGoal, WorldInteraction } from './sprite-geometry.mjs';
import { SoundScheduler } from './audio.mjs';
import { SceneTravel, canPredict, primeArrival, estimateTravel } from './scene-travel.mjs';
import { StagedResourceLoader } from './resource-loader.mjs';
import {
  PointerGestureController,
  ClassicKeyboardController,
  SmartCastCursor,
  WorldPrimaryHold,
  VirtualJoystick,
  MobileSkillPad,
  classifyViewport,
} from './touch-input.mjs';

const $ = id => document.getElementById(id);
const us = () => Math.round(performance.now() * 1000);

let boot, wasmModule, wasmInstance = null, activeMapId;
let activeModules;
let applyMapDeltaFn = null;
let client, view, scene, socket, session, heartbeat, ping, reconnectTimer;
const pacer = new FramePacer();
const runtimeLog = new RuntimeLog();
runtimeLog.watch(pacer);
watchFrameInput(pacer);
const transport = new AdaptiveTransport();
const sessions = SessionPool.fromPage();
let socketWatch, stopMaintenance, maintenance = false;
let scenePreparation;
let capacityRetries = 0, sessionRetries = 0, connection = 0;
let showBlocked = false, diagnostics = false, goal = null, lastSample;
let dragGoal = null, pendingRoute = null, lastTime = performance.now();
let hidden = document.hidden, pendingStop = false, continuousFrame = false, hudCollapsed = false;
let lastStatusText = '';
let callbackRing=0;
let packetWorkMs = 0, refreshHealth = null, metricsAt = -Infinity;
let decodeRingIdx = 0, frameMsRingIdx = 0, sampleRingIdx = 0;

async function stageDestination(target,indexed,{signal,landing,task}={}) {
  const geometry = indexed ?? await prepareScene(target,{signal,task});
  if (!view?.worldRenderer?.reuseAcrossMaps) {
    await SpriteView.prepareLanding?.($('world'),geometry,{signal,landing,task,zoom:view?.zoom});
  }
  if (view) primeArrival(view,geometry,{signal,landing,release:loader.release,task});
  return geometry;
}

const travel = new SceneTravel(async (mapId,{signal,landing,cacheOnly,task})=>{
  const compact = view.cache.maxBytes <= 64*1024*1024;
  const onScene = (target,indexed) => stageDestination(target,indexed,{signal,landing,task});
  return mapId === boot.scene.mapId
    ? {scene:boot.scene,mapBuffer:boot.mapBuffer,geometry:await onScene(boot.scene)}
    : loader.previewMapBundle(mapId,{signal,compact,onScene,cacheOnly,task});
},{estimate:id=>estimateTravel(id,boot.scene,loader.release)});

function hintScene(mapId,landing) {
  if (mapId===activeMapId || scene.prefetchAhead===false || !canPredict(view) ||
      (!loader.release && mapId!==boot.scene.mapId)) return false;
  return travel.hint(mapId,landing);
}

const metrics = {
  receivedBytes: 0,
  sentBytes: 0,
  frames: 0,
  backgroundSamples: 0,
  backgroundSampleMs: 0,
  decodeMs: [],
  frameMs: [],
  frameCosts: [],
  callbackGaps: [],
  lifecycle: [],
  samples: [],
  errors: [],
  maxRawPx: 0,
  maxReplayPx: 0,
  maxDisplayLagPx: 0,
  displayFailures: 0,
  runMode: true,
  webSocketFallbacks: 0,
};

let battlePanel = null,
  performanceCapture = null,
  performanceButton = null,
  performanceMemoryAt = 0,
  performanceFinished = false,
  sound = null,
  loader = null,
  gestures = null,
  keyboard = null,
  smartCursor = new SmartCastCursor(),
  primaryHold = new WorldPrimaryHold(),
  worldInteraction = null,
  joystick = null,
  skillPad = null;

worldInteraction = new WorldInteraction({
  smartCursor,
  getScene: () => scene,
  getRemotes: () => metrics.remotes ?? [],
  getActors: () => battlePanel?.actors ?? new Map(),
  getVitals: () => battlePanel?.vitalById ?? new Map(),
  getDrops: () => battlePanel?.groundDrops ?? [],
  getStalls: () => battlePanel?.extension?.getStalls?.() ?? [],
});
globalThis.infiniteWorldInteraction = worldInteraction;
globalThis.registerInfiniteClientExtension = ext => worldInteraction.registerExtension(ext);

function pushRing(arr, val, cap, idx) {
  if (arr.length < cap) arr.push(val);
  else arr[idx % cap] = val;
  return idx + 1;
}

function syncViewportLayout() {
  const vp = classifyViewport(globalThis.innerWidth, globalThis.innerHeight);
  document.body.classList?.toggle?.('compact-hud', vp.compact);
  document.body.classList?.toggle?.('battle-mode', Boolean(battlePanel));
  const toggle = $('hud-toggle');
  if (toggle) toggle.hidden = !vp.compact || !battlePanel;
}

function lifecycle(type) {
  metrics.lifecycle.push({ type, at: performance.now(), hidden, connection, pendingStop });
  if (metrics.lifecycle.length > 64) metrics.lifecycle.shift();
}

function distribution(values) {
  if (!values.length) return null;
  const v = [...values].sort((a, b) => a - b);
  const q = p => v[Math.min(v.length - 1, Math.ceil(v.length * p) - 1)];
  return {
    count: v.length,
    mean: v.reduce((s, x) => s + x, 0) / v.length,
    p50: q(0.5),
    p95: q(0.95),
    p99: q(0.99),
    max: v.at(-1),
  };
}

function timing() {
  const f = metrics.frameCosts;
  return {
    scope:
      'Recent bounded samples. CPU covers drawn callbacks without browser layout/composite/GPU. frameGap tracks callbacks and drawGap includes intentional skipped slots. Background/resume gaps are separate, not discarded.',
    frames: f.length,
    frameGapMs: distribution(metrics.callbackGaps),
    drawGapMs: distribution(f.filter(x => x.continuous).map(x => x.gapMs)),
    resumeGapMs: distribution(f.filter(x => !x.continuous).map(x => x.gapMs)),
    sampleMs: distribution(f.map(x => x.sampleMs)),
    remotesMs: distribution(f.map(x => x.remotesMs)),
    renderSubmitMs: distribution(f.map(x => x.renderMs)),
    pageMs: distribution(f.map(x => x.pageMs)),
    callbackCpuMs: distribution(f.map(x => x.cpuMs)),
    decodeMs: distribution(metrics.decodeMs),
  };
}

function error(e) {
  runtimeLog.add('error');
  const message = e instanceof Error ? e.message : String(e);
  metrics.errors.push(message);
  performanceCapture?.count('errors');
  $('error').textContent = message;
  console.error(e);
}

function send(kind, x = 0, y = 0) {
  if (kind === 0) {
    pendingStop = true;
    pendingRoute = null;
  }
  if (kind === 3) {
    if (pendingStop) kind = 0;
    else if (pendingRoute) {
      kind = 4;
      ({ x, y } = pendingRoute);
    }
  }
  try {
    const inputAt = performance.now();
    if (!client?.send(socket, kind, x, y, Math.round(inputAt * 1000))) return false;
    if (kind >= 5 && kind <= 7) loader.delivery?.combat();
    if (kind !== 3) pacer.wake();
    performanceCapture?.command(connection, client.seq, kind, lastSample, inputAt);
    if (kind !== 3) {
      pendingStop = false;
      pendingRoute = null;
    }
    metrics.sentBytes += 40;
    return true;
  } catch (e) {
    error(e);
    socket?.close();
    return false;
  }
}

function requestApplication(kind, argument, extra) {
  try {
    const length = client?.sendApplication?.(socket, kind, argument, us(), extra) ?? 0;
    metrics.sentBytes += length;
    return length > 0;
  } catch (e) {
    error(e);
    return false;
  }
}

function requestVariableApplication(kind, payloadBytes, options) {
  try {
    const length =
      client?.sendVariableApplication?.(socket, kind, payloadBytes, us(), options) ?? 0;
    metrics.sentBytes += length;
    return length > 0;
  } catch (e) {
    error(e);
    return false;
  }
}

function buildTower(towerId, x, y) {
  if (![towerId, x, y].every(n => Number.isInteger(n) && n >= 0 && n <= 65535)) return false;
  if (x <= 255 && y <= 255) return requestApplication(100, towerId * 65536 + x * 256 + y);
  return requestApplication(103, x * 65536 + y, towerId);
}

function stop() {
  gestures?.pointerCancel();
  joystick?.pointerCancel();
  primaryHold.clear();
  battlePanel?.cancelPendingApproach?.();
  dragGoal = pendingRoute = null;
  goal = null;
  pendingStop = true;
  send(0);
}

function suspendHeld() {
  keyboard?.blur();
  if (gestures?.isDragging || joystick?.active) stop();
}

function backgroundProgress(updates) {
  if (!hidden || !client.ready || !updates.some(u => [2, 3, 8].includes(u.result))) return;
  const start = performance.now();
  client.sample(us());
  metrics.backgroundSamples++;
  metrics.backgroundSampleMs += performance.now() - start;
}

function destinations() {
  for (const d of (scene.destinations ?? []).slice(0, 8)) {
    const url = new URL(d.url, location.href);
    if (!['http:', 'https:'].includes(url.protocol)) continue;
    const button = document.createElement('button');
    button.textContent = d.label;
    button.onclick = () => {
      sound?.play('ui');
      stop();
      ++connection;
      travel.reset();
      scenePreparation?.abort();
      sessions.cancel();
      socketWatch?.stop();
      clearInterval(heartbeat);
      clearInterval(ping);
      clearTimeout(reconnectTimer);
      client.disconnect();
      socket?.close();
      location.assign(url.href);
    };
    $('destinations').append(button);
  }
}

function resolveReachableGoal(targetUnits, shoreline = true) {
  if (!client?.ready) return null;
  if (client.e?.select_route_goal || !shoreline) {
    return client.selectGoal(targetUnits, scene.targetRadius, shoreline);
  }
  // Older WASM modules do not expose component-aware shoreline selection.
  const direct = client.selectGoal(targetUnits, scene.targetRadius);
  if (direct) return direct;
  // Connected-component shoreline fallback for deep lake / large palace obstacles (> 32 cells)
  const startUnits = lastSample?.authority ?? lastSample?.logical ?? null;
  if (!startUnits) return null;
  const edgeClear =
    typeof client.segmentClear === 'function'
      ? (ax, ay, bx, by) => client.segmentClear({ x: ax, y: ay }, { x: bx, y: by })
      : null;
  const shore = selectConnectedShorelineGoal(scene, startUnits, targetUnits, edgeClear);
  if (!shore) return null;
  return client.selectGoal(shore, 2) ?? shore;
}

function selectHoldPoint(point) {
  if (!point || !client?.ready) return false;
  const selected = resolveReachableGoal({
    x: Math.round(point.x * 16),
    y: Math.round(point.y * 16),
  });
  if (!selected) {
    $('error').textContent = '附近没有可达落点，请换个位置';
    return false;
  }
  battlePanel?.cancelPendingApproach?.();
  if (send(2, selected.x, selected.y)) {
    dragGoal = selected;
    goal = { x: selected.x / 16, y: selected.y / 16 };
    $('error').textContent = '';
    return true;
  }
  return false;
}

function commitRouteWorldPoint(point) {
  if (!point || !client?.ready) return false;
  const selected = resolveReachableGoal({
    x: Math.round(point.x * 16),
    y: Math.round(point.y * 16),
  });
  if (!selected) {
    $('error').textContent = '附近没有可达落点，请换个位置';
    return false;
  }
  battlePanel?.cancelPendingApproach?.();
  dragGoal = null;
  if (!send(4, selected.x, selected.y)) {
    pendingRoute = selected;
    return false;
  }
  goal = { x: selected.x / 16, y: selected.y / 16 };
  $('error').textContent = '';
  return true;
}

function navigate(point, radiusUnits, trigger = point) {
  if (!client?.ready) return false;
  const selected = resolveReachableGoal(point, radiusUnits == null);
  if (!selected || (radiusUnits != null && Math.hypot(selected.x - trigger.x, selected.y - trigger.y) > radiusUnits)) {
    $('error').textContent = '目标附近没有可到达的交互位置';
    return false;
  }
  gestures?.pointerCancel();
  dragGoal = pendingRoute = null;
  if (!send(4, selected.x, selected.y)) return false;
  $('error').textContent = '';
  goal = { x: selected.x / 16, y: selected.y / 16 };
  return true;
}

async function connect(handover = null) {
  runtimeLog.add('connect',{handover:Number(!!handover)});
  const generation = ++connection;
  scenePreparation?.abort();
  sessions.cancel();
  stopMaintenance?.();
  maintenance = false;
  loader.delivery?.connecting();
  socketWatch?.stop();
  gestures?.pointerCancel();
  joystick?.pointerCancel();
  primaryHold.clear();
  smartCursor.clear();
  dragGoal = pendingRoute = null;
  goal = null;
  pendingStop = false;
  clearInterval(heartbeat);
  clearInterval(ping);
  heartbeat = ping = null;
  clearTimeout(reconnectTimer);
  if (client) client.disconnect();
  socket?.close();
  $('status').textContent = lastStatusText = '正在连接…';
  continuousFrame = false;
  packetWorkMs = 0;
  const lightLoad=view?.resourceBudget?.lightLoad;
  view?.pauseMeasurements?.({redirect:!!handover});
  lifecycle('connect');

  if (!handover) {
    travel.reset();
    let fresh;
    try {
      fresh = await sessions.fresh(location.search);
    } catch (e) {
      if (generation !== connection) return;
      if (e.terminal) throw e;
      const delay = sessions.retryDelay(e, sessionRetries++);
      const message = e.maintenance ? '服务器维护中，恢复接入后将自动重连…' : e.busy
        ? `服务器正在分批接入${e.waiting ? '，排队中 ' + e.waiting + ' 人' : ''}，约 ${Math.ceil(delay / 1000)} 秒后自动重试…`
        : '会话暂时不可用，正在重试…';
      $('status').textContent = lastStatusText = message;
      if ($('loading').style.display !== 'none') $('loading').textContent = message;
      reconnectTimer = setTimeout(() => {
        if (generation === connection) connect().catch(error);
      }, delay);
      return;
    }
    if (generation !== connection) return;
    if (fresh.error) throw Error(fresh.error);
    sessionRetries = 0;
    session = fresh;
  }

  const targetMap = handover ? handover.mapId : (session.mapId ?? boot.scene.mapId);
  if ((!handover || targetMap != null) && activeMapId !== targetMap) {
    $('loading').style.display = '';
    watchLoading();
    $('loading').textContent = '正在加载目标地图…';
    const mapStarted=performance.now();
    try {
      const request = scenePreparation = new AbortController();
      const signal = request.signal;
      const preview = travel.takeReady(targetMap,{signal}) ?? await travel.take(targetMap,{signal,waitMs:32,indexMs:250});
      signal.throwIfAborted();
      const bundle = preview ?? (targetMap === boot.scene.mapId ? boot :
        await loader.loadMapBundle(targetMap, scene === boot.scene && boot.scene.mapId == null,
          (target,indexed) => stageDestination(target,indexed,{signal}),{signal,lightLoad}));
      if (generation !== connection) return;
      if (bundle) await activateScene(bundle, generation, undefined, request);
    } catch (e) {
      if (generation !== connection) return;
      error(e);
      scenePreparation?.abort();
      $('loading').textContent = '地图加载失败，正在重新获取会话…';
      reconnectTimer = setTimeout(() => {
        if (generation === connection) connect().catch(error);
      }, 1500);
      return;
    }
    if (generation !== connection) return;
    activeMapId = targetMap;
    loader.delivery?.mapLoaded(performance.now()-mapStarted);
    // Re-enter the normal queue with the loaded scene still active. A fresh
    // grant can change the destination, epoch, transport or bootstrap keys.
    // A handover has its own single-use hello bound to the chosen endpoint.
    if (!handover && sessions.needsRenewal(session)) {
      $('loading').textContent = '地图已加载，正在更新入场凭证…';
      return connect();
    }
  } else travel.reset();

  if (session.wireBootstrap) {
    client.configureSecurity(
      Uint8Array.from(atob(session.wireBootstrap), c => c.charCodeAt(0)),
    );
  } else {
    client.configureSecurity(null);
  }

  // Handover grants bind a specific WS endpoint. Only fresh battle sessions
  // may opt into the hybrid transport.
  socket = !handover && scene.mode === 'battle'
    ? transport.open(session)
    : new WebSocket(handover?.ws ?? session.ws);
  client.setDatagramMode(Boolean(socket.isWebTransport));
  socket.binaryType = 'arraybuffer';
  const ws = socket;
  socketWatch = ws.isWebTransport ? null : watchSocket(() => {
    if (generation !== connection) return;
    // Browser TCP shutdown may take minutes. Retire handlers immediately.
    ws.onclose?.({code:1006});
    ws.close();
  });
  if (performanceCapture) {
    const nativeSend = ws.send.bind(ws);
    ws.send = data => {
      nativeSend(data);
      performanceCapture.count('sentBytes', data.byteLength ?? data.length);
    };
  }

  ws.onopen = () => {
    if (generation !== connection) return;
    runtimeLog.add('open',{wt:Number(!!ws.isWebTransport)});
    const token =
      handover?.hello ?? Uint8Array.from(atob(session.token), c => c.charCodeAt(0));
    const packet = client.hello(token);
    ws.send(packet);
    metrics.sentBytes += packet.length;
    if (!handover) stopMaintenance = sessions.watchMaintenance(session, paused => {
      if (generation === connection) maintenance = paused;
    });
  };

  const onAckSent = length => { metrics.sentBytes += length; };
  ws.onmessage = event => {
    if (generation !== connection) return;
    try {
      const bytes = new Uint8Array(event.data);
      const begin = performance.now();
      performanceCapture?.count('receivedBytes', bytes.length);
      performanceCapture?.count('packets');

      const wasReady = client.ready;
      const packet = client.receive(bytes, us(), { isDatagram: !!event.isDatagram, ackSocket: ws, onAckSent });
      if (!wasReady && client.ready) {
        runtimeLog.add('ready',{wt:Number(!!ws.isWebTransport)});
        pacer.reset();
      }
      if (client.combatTiming?.awaitingDraw) pacer.wake();
      if (!packet) return;
      if (packet.ack) {
        if (packet.ackUnreliable) ws.sendUnreliable(packet.ack);
        else ws.send(packet.ack);
        metrics.sentBytes += packet.ack.length;
      }
      const stalled = pacer.lastCallback != null && begin-pacer.lastCallback >= 120;
      const gameMs = transport.observe(ws, packet, client.ready, event.isDatagram, stalled);
      if (!handover && gameMs !== undefined) sessions.observePath(session, gameMs);
      socketWatch?.observe(packet, client.ready, event.isDatagram);
      const updates = packet.updates ?? [packet];

      if (battlePanel?.receiveBatch) {
        battlePanel.receiveBatch(updates);
      } else {
        for (const u of updates) battlePanel?.receive(u);
      }

      if (loader.delivery?.share && personalCombat(battlePanel)) loader.delivery.combat();
      for (const update of updates) {
        if (pacer.receive(update,battlePanel?.state?.owner?.id)) loader.delivery?.combat();
        if (update.result === 1 && applyMapDeltaFn) {
          applyMapDeltaFn(scene, null, true);
        }
        if (update.mapDelta && applyMapDeltaFn) {
          applyMapDeltaFn(scene, update.mapDelta, false);
        }
        if (update.privateDelta) {
          worldInteraction.notifyPrivateDelta(update.privateDelta);
        }
        worldInteraction.notifyBattleUpdate(update);
        if (update.rejected) {
          performanceCapture?.rejected(connection, update.rejected.sequence);
          if (update.rejected.reason === 2) keyboard?.noteInterrupted();
        }
        if ([2, 3, 4, 8].includes(update.result) && battlePanel?.state) {
          performanceCapture?.receipt(connection, battlePanel.state.received);
        }
        if (update.result === 8) {
          // Preserve physically held WASD keys across relocation so movement resumes cleanly!
          keyboard?.noteInterrupted();
          gestures?.pointerCancel();
          primaryHold.clear();
          battlePanel?.cancelPendingApproach?.();
          dragGoal = pendingRoute = null;
          goal = null;
          pendingStop = false;
          lifecycle('relocation');
        }
      }

      const flushedBytes = client.flushApplicationQueue?.(ws, us()) ?? 0;
      if (flushedBytes > 0) metrics.sentBytes += flushedBytes;

      const decodeMs = performance.now() - begin;
      if (!hidden) packetWorkMs += decodeMs;
      performanceCapture?.record('decodeMs', decodeMs);
      decodeRingIdx = pushRing(metrics.decodeMs, decodeMs, 2048, decodeRingIdx);
      backgroundProgress(updates);
      metrics.receivedBytes += bytes.length;

      if (updates.some(u => u.result === 14)) {
        const next = client.takeRedirect?.();
        if (next) {
          connect(next).catch(error);
          return;
        }
      }
      if (client.ready) {
        capacityRetries = 0;
        if ($('loading').style.display !== 'none') {
          $('loading').style.display = 'none';
          clearTimeout(loadingTimer);
          $('loading-incident').hidden=true;
          if (!diagnostics) $('trace').hidden=true;
        }
        if (!heartbeat) {
          heartbeat = setInterval(() => {
            metrics.sentBytes += client.retryApplication?.(socket, us()) ?? 0;
            if (!hidden && keyboard?.syncHeldDirection(lastSample)) return;
            if (
              pendingStop ||
              pendingRoute ||
              (!hidden &&
                ((keyboard?.wasdEnabled && keyboard.heldMoveKeys.size > 0) ||
                  gestures?.isDragging ||
                  joystick?.active))
            ) {
              send(3);
            }
          }, 250);
          const calibrate = () => {
            if (ws.readyState === 1 && !hidden) {
              try {
                const p = client.ping(us());
                ws.send(p);
                metrics.sentBytes += p.length;
              } catch (e) {
                error(e);
              }
            }
          };
          calibrate();
          ping = setInterval(calibrate, 500);
        }
      }
    } catch (e) {
      error(e);
      ws.close();
    }
  };

  ws.onclose = event => {
    if (generation !== connection) return;
    runtimeLog.add('close',{wt:Number(!!ws.isWebTransport),code:event?.code,
      unexpected:Number(!hidden && !maintenance && ![1000,1001].includes(event?.code))});
    socketWatch?.stop();
    stopMaintenance?.();
    maintenance = false;
    loader.delivery?.connecting();
    ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
    if (!handover && !ws.isWebTransport && !client.ready && event.code === 1006)
      sessions.failedPath(session);
    if (!ws.retryViaWebSocket && event.code !== 1013) sessions.rotate();
    clearInterval(heartbeat);
    clearInterval(ping);
    heartbeat = ping = null;
    client.disconnect();
    gestures?.pointerCancel();
    joystick?.pointerCancel();
    primaryHold.clear();
    dragGoal = pendingRoute = null;
    goal = null;
    let delay = sessions.delay(0);
    let message = '连接已断开，正在恢复…';
    if (ws.retryViaWebSocket) {
      metrics.webSocketFallbacks++;
      // Spread retries after a shared outage. connect() fetches a new grant.
      delay = 150 + Math.floor(Math.random() * 350);
      message = '正在切换到 WebSocket…';
    } else if (event.code === 1013) {
      capacityRetries = Math.min(capacityRetries + 1, 4);
      delay = Math.min(30000, 5000 * 2 ** (capacityRetries - 1)) + Math.floor(Math.random() * 1500);
      message = `服务端暂未接纳角色，约 ${Math.ceil(delay / 1000)} 秒后重试…`;
      if ($('loading').style.display !== 'none') $('loading').textContent = message;
    }
    $('status').textContent = lastStatusText = message;
    reconnectTimer = setTimeout(() => {
      if (generation === connection) connect().catch(error);
    }, delay);
  };

  ws.onerror = () => {
    if (generation === connection) $('status').textContent = lastStatusText = '连接暂时不可用';
  };
}

function draw(now) {
  if (client?.ready && !hidden) {
    try {
      const begin = performance.now();
      const s = client.sample(us());
      const sampleEnd = performance.now();
      lastSample = s;
      metrics.maxRawPx = Math.max(metrics.maxRawPx, s.rawError / 16);
      metrics.maxReplayPx = Math.max(metrics.maxReplayPx, s.replayError / 16);
      const displayLagPx =
        Math.hypot(
          s.predictedPresentation.x - s.presentation.x,
          s.predictedPresentation.y - s.presentation.y,
        ) / 16;
      metrics.maxDisplayLagPx = Math.max(metrics.maxDisplayLagPx, displayLagPx);
      metrics.displayFailures = s.displayFailures;

      keyboard?.syncHeldDirection(s);
      keyboard?.tick(now, document.activeElement);

      // Keep prediction, acknowledgements and held controls on every
      // callback. Only the presentation path below may skip a slot.
      if (!continuousFrame) pacer.reset();
      else if (pacer.lastCallback!=null)
        callbackRing=pushRing(metrics.callbackGaps,now-pacer.lastCallback,2048,callbackRing);
      const active=playing(s,battlePanel) || gestures?.activeDrag || gestures?.primaryHold ||
        gestures?.pinching || joystick?.active || skillPad?.active || keyboard?.heldMoveKeys.size || keyboard?.skillHold ||
        (performanceCapture && !performanceFinished);
      if (!pacer.due(now,view,active,scene.dynamicFrameRate ?? scene.adaptiveQuality ?? true)) {
        gestures?.tick(now);
        return;
      }
      const dt=now-lastTime;
      lastTime=now;
      metrics.frames++;
      const remoteBegin = performance.now();
      const remotes = client
        .remotes(us())
        .filter(r => !battlePanel || (battlePanel.remoteVisible?.(r) ?? true));
      const remoteEnd = performance.now();
      battlePanel?.prepareRemotes?.(remotes);
      metrics.remotes = remotes;
      if (remotes.some(r=>r.motion?.moving)) pacer.observeMotion();

      if (s.motion?.moving) sound?.play('step', now);
      const position = { x: s.presentation.x / 16, y: s.presentation.y / 16 };
      const serverNowMs = battlePanel?.serverNow?.(now) ?? now;
      battlePanel?.render(view, remotes, s, now);
      if (battlePanel?.visibleProjectileCount) pacer.observeMotion();
      const extOverlay = worldInteraction.collectExtensionOverlays(now, {
        position,
        sample: s,
        remotes,
        serverNowMs,
      });
      if (battlePanel?.worldOverlay) {
        if (extOverlay.vfx.length) battlePanel.worldOverlay.vfx.push(...extOverlay.vfx);
        if (extOverlay.stalls.length) battlePanel.worldOverlay.stalls.push(...extOverlay.stalls);
        if (extOverlay.expressions.length) {
          battlePanel.worldOverlay.expressions.push(...extOverlay.expressions);
        }
        if (extOverlay.labels.length) battlePanel.worldOverlay.labels.push(...extOverlay.labels);
        if (extOverlay.bars.length) battlePanel.worldOverlay.bars.push(...extOverlay.bars);
      }
      const link = transport.diagnostics?.(socket) ??
        (socket?.bufferedAmount ? {buffered:socket.bufferedAmount} : null);
      const decodeMs = packetWorkMs;
      packetWorkMs = 0;
      view.draw(position, now, {
        paced: pacer.target>0,
        callbackGapMs: pacer.callbackGap,
        continuous: continuousFrame,
        workMs: performance.now() - begin,
        decodeMs,
        link,
        motion: s.motion,
        epoch: s.epoch,
        blocked: showBlocked,
        goal,
        remotes,
        combat: battlePanel?.presentation,
        owner: battlePanel?.state?.owner.id,
        appearances: battlePanel?.appearances,
        actors: battlePanel?.actors,
        groundDrops: battlePanel?.groundDrops,
        worldOverlay: battlePanel?.worldOverlay ?? extOverlay,
        serverNowMs,
        authority: diagnostics ? { x: s.authority.x / 16, y: s.authority.y / 16 } : null,
      });
      if (travel.job || scene.portals?.length || scene.streamingEdges?.length) {
        travel.update(scene, position, now, {
          epoch:s.epoch, selected:battlePanel?.pendingApproach?.target?.portal,
          onlyMap:loader.release ? null : boot.scene.mapId,
          view, enabled:!hidden && (loader.release!=null || boot.scene.mapId!=null),
        });
      }
      const renderEnd = performance.now();
      runtimeLog.frame(pacer,renderEnd-begin,link,view.cache?.queuedCount);
      if (!view.contextLost) client.combatTiming?.submitted(renderEnd,
        diagnostics && !view.worldRenderer ? view.gl : null);
      loader.delivery?.gameFrame(link,pacer.callbackGap,renderEnd-begin,pacer.recovering || (s.frozen && s.pending));
      refreshHealth?.();
      frameMsRingIdx = pushRing(metrics.frameMs, renderEnd - begin, 2048, frameMsRingIdx);

      if (diagnostics) {
        sampleRingIdx = pushRing(
          metrics.samples,
          {
            at: now,
            tick: String(s.tick),
            intent: String(s.intent),
            phase: s.phase,
            authorityPhase: s.authorityPhase,
            pending: s.pending,
            authority: s.authority,
            logical: s.logical,
            display: s.presentation,
            predictedDisplay: s.predictedPresentation,
            displayLagPx,
            displayWork: s.displayWork,
            displayWaiting: s.displayWaiting,
            moving: s.motion.moving,
            facing: view.animation.angle,
            rawPx: s.rawError / 16,
            replayPx: s.replayError / 16,
            frameGapMs: pacer.callbackGap,
            drawGapMs: dt,
          },
          4096,
          sampleRingIdx,
        );
      }

      const nextStatus = maintenance ? '服务器即将维护，已暂停新登录和重连，请提前下线。' :
        s.frozen && (s.pending || s.phase === 1 || s.phase === 2)
          ? '等待服务器确认…'
          : s.pending
            ? '目标已发送…'
            : [
                '右键地面移动 / 左键交互攻击',
                '正在规划路线…',
                metrics.runMode ? '正在跑步移动' : '正在走路移动',
                s.authorityPhase === 3 ? '已到达目标' : '正在确认到达',
                '前方有阻挡',
                '没有可达路线',
                '已停止移动',
                '移动已暂停',
              ][s.phase];
      if (nextStatus !== lastStatusText) {
        lastStatusText = nextStatus;
        $('status').textContent = nextStatus;
      }

      // Keep the underlying samples at full rate. Updating diagnostic text
      // must not compete with input and rendering on an overloaded frame.
      if (diagnostics && (!view.cpuLimited || now-metricsAt>=200)) {
        metricsAt=now;
        const response = client.combatTiming?.latestLine() ?? '';
        const variation = link?.uplinkExtraMs == null ? '' :
          `心跳额外等待 (ms)  上行 ${link.uplinkExtraMs} / 回程 ${link.returnExtraMs}${link.connectionBusy?' · 战斗与移动优先':''}\n`;
        $('metrics').textContent = response + variation + `服务 tick ${s.tick} / 输入 ${s.intent}\n预测待确认 ${s.pending} / 本地工作 ${s.navigationWork}\n纠正峰值 ${metrics.maxReplayPx.toFixed(2)} px\n显示滞后 ${displayLagPx.toFixed(2)} px / 恢复失败 ${s.displayFailures}\n收 / 发 ${(metrics.receivedBytes / 1024).toFixed(1)} / ${(metrics.sentBytes / 1024).toFixed(1)} KiB\n渲染 ${view.ground ? '3D' : '2.5D'} ${Math.round((view.renderScale ?? 1) * 100)}% / 待上传 ${((view.cache?.readyBytes ?? 0) / 1048576).toFixed(1)} MiB\n绘制 ${view.drawCalls} 批 / 裁剪 ${view.culledCount} / 纹理 ${(view.textureBytes / 1048576).toFixed(1)} MiB (驱逐 ${view.evictions})\nWASM ${(client.e.memory.buffer.byteLength / 1048576).toFixed(2)} MiB / 音效 ${sound?.metrics.played ?? 0}`;
      }

      gestures?.tick(now);
      const end = performance.now();
      metrics.frameCosts[(metrics.frames - 1) % 2048] = {
        at: now,
        continuous: continuousFrame,
        gapMs: dt,
        sampleMs: sampleEnd - begin,
        remotesMs: remoteEnd - remoteBegin,
        renderMs: renderEnd - remoteEnd,
        pageMs: remoteBegin - sampleEnd + (end - renderEnd),
        cpuMs: end - begin,
        phase: s.phase,
        diagnostics,
        loading: view.loading,
        queued: view.cache?.queuedCount ?? view.queue.length,
        textureBytes: view.textureBytes,
      };

      if (performanceCapture) {
        let actorsInView = 0;
        for (const p of remotes) {
          const {x,y} = view.screenPoint(p.x, p.y);
          if (x >= 0 && x <= view.width && y >= 0 && y <= view.height) actorsInView++;
        }
        const visibleProjectiles = battlePanel?.visibleProjectileCount ?? 0;
        performanceCapture.frame({
          at: end,
          gap: dt,
          continuous: continuousFrame,
          sample: s,
          connection,
          costs: {
            sampleMs: sampleEnd - begin,
            remotesMs: remoteEnd - remoteBegin,
            renderMs: renderEnd - remoteEnd,
            pageMs: remoteBegin - sampleEnd + (end - renderEnd),
            cpuMs: end - begin,
          },
          drawCalls: view.drawCalls,
          visibleActors: actorsInView + 1,
          visibleProjectiles,
          wasmBytes: client.e.memory.buffer.byteLength,
          textureBytes: view.textureBytes,
          queuedResources: view.cache?.queuedCount ?? view.queue.length,
        });
        if (now - performanceMemoryAt >= 1000) {
          performanceMemoryAt = now;
          const heap = performance.memory?.usedJSHeapSize;
          performanceCapture.capabilities.jsHeap = Number.isFinite(heap);
          performanceCapture.peak('jsHeapBytes', heap);
        }
        if (performanceCapture.phase() === 'done' && !performanceFinished) {
          performanceFinished = true;
          performanceCapture.dispose();
          performanceButton.textContent = '采样已完成';
          dispatchEvent(new CustomEvent('infinite-performance-complete'));
        }
      }
      continuousFrame = true;
    } catch (e) {
      error(e);
      continuousFrame = false;
      client.disconnect();
      socket?.close();
    }
  } else {
    continuousFrame = false;
    if (pacer.target) pacer.reset();
  }
}

keyboard = new ClassicKeyboardController({
  wasdEnabled: false,
  smartCastEnabled: false,
  onDirection: (dx, dy) => {
    gestures?.pointerCancel();
    battlePanel?.cancelPendingApproach?.();
    dragGoal = pendingRoute = null;
    goal = null;
    const v = viewMove(view, dx, dy);
    return send(1, v.x, v.y);
  },
  onStop: () => stop(),
  onSkillSlot: (slot, { smartCast }) => {
    if (!battlePanel) return null;
    const worldPt =
      smartCast && view ? smartCursor.project(pt => inputPoint(view, pt.x, pt.y)) : null;
    if (smartCast && smartCursor.point && !worldPt && view?.worldRenderer?.intersect) return null;
    return battlePanel.triggerSkillSlot?.(slot, {
      smartCast,
      worldPoint: worldPt,
      ownerSample: lastSample,
      currentOwner: () => lastSample,
      remotes: metrics.remotes ?? [],
    });
  },
  onQuickItem: slot => {
    battlePanel?.triggerQuickItem?.(slot);
  },
  onToggleMoveMode: isRun => {
    metrics.runMode = isRun;
    sound?.play('ui');
    // Optional application hook (3006 walk/run mode) when hosted by full realm rules
    requestApplication(24, isRun ? 1 : 0);
  },
});

gestures = new PointerGestureController({
  minZoom: 0.65,
  maxZoom: 2.5,
  dragIntervalMs: 100,
  tapSlopPx: 10,
  longPressMs: 500,
  onUnlockAudio: () => sound?.unlock(),
  onPointerHover: (cx, cy) => smartCursor.remember({ x: cx, y: cy }),
  onSecondaryContext: (cx, cy) => {
    if (!view) return false;
    const point = worldInteraction.screenToWorld(cx, cy);
    if (!point) return false;
    if (
      worldInteraction.dispatchSecondary(
        { x: cx, y: cy },
        { ctrlHeld: keyboard?.ctrlHeld ?? false },
        point,
      )
    ) {
      return true;
    }
    return Boolean(
      battlePanel?.secondaryContext?.(
        point,
        { x: cx, y: cy },
        metrics.remotes ?? [],
      ),
    );
  },
  onLongPress: (cx, cy) => {
    if (!view) return false;
    const point = worldInteraction.screenToWorld(cx, cy);
    if (!point) return false;
    if (
      worldInteraction.dispatchSecondary(
        { x: cx, y: cy },
        { ctrlHeld: keyboard?.ctrlHeld ?? false, longPress: true },
        point,
      )
    ) {
      return true;
    }
    return Boolean(
      battlePanel?.secondaryContext?.(
        point,
        { x: cx, y: cy },
        metrics.remotes ?? [],
      ),
    );
  },
  onTapPrimary: (cx, cy, event) => {
    if (!view) return false;
    const worldPt = worldInteraction.screenToWorld(cx, cy);
    if (!worldPt) {
      primaryHold.clear();
      return false;
    }
    const extAction = worldInteraction.dispatchPrimary(
      { x: cx, y: cy },
      { ctrlHeld: keyboard?.ctrlHeld ?? false, event },
      worldPt,
    );
    if (extAction) {
      primaryHold.clear();
      return extAction;
    }
    if (!battlePanel) {
      // Pure movement demo scene fallback: left-click also moves cleanly.
      return commitRouteWorldPoint(worldPt);
    }
    const action = battlePanel.pick(worldPt, metrics.remotes ?? [], lastSample, {
      ctrlHeld: keyboard.ctrlHeld,
    });
    if (action && typeof action === 'object' && action.combat) {
      const scope = {
        connection,
        owner: battlePanel.state?.owner.id ?? '',
        selectedSkill: action.kind === 'skill' ? action.skillId : null,
      };
      primaryHold.begin(scope, true, action.target ?? null, Boolean(action.repeatable));
    } else {
      primaryHold.clear();
    }
    return action;
  },
  onPrimaryRepeatPlan: (_cx, _cy, action) => {
    if (!battlePanel || !action?.combat) return null;
    const scope = {
      connection,
      owner: battlePanel.state?.owner.id ?? '',
      selectedSkill: action.kind === 'skill' ? action.skillId : null,
    };
    const plan = primaryHold.repeatPlan(
      scope,
      client?.ready,
      scene?.attackSpeed ?? 1,
      Boolean(action.repeatable),
      id => battlePanel.state?.targets.find(t => t.id === id),
    );
    if (!plan) return null;
    return {
      ...plan,
      repeat: () => {
        if (!client?.ready || !battlePanel) return false;
        const stillValid = primaryHold.repeatPlan(
          scope,
          client.ready,
          scene?.attackSpeed ?? 1,
          Boolean(action.repeatable),
          id => battlePanel.state?.targets.find(t => t.id === id),
        );
        if (!stillValid) return false;
        if (action.kind === 'skill') return send(7, action.skillId, 0);
        if (action.target) return battlePanel.choose(action.target);
        return false;
      },
    };
  },
  onCommitRoute: (cx, cy) => {
    if (!view) return;
    primaryHold.clear();
    commitRouteWorldPoint(inputPoint(view, cx, cy));
  },
  onDragStep: (cx, cy) => {
    if (!view) return;
    primaryHold.clear();
    dragGoal = pendingRoute = null;
    selectHoldPoint(inputPoint(view, cx, cy));
  },
  onReleaseRoute: () => {
    if (dragGoal) {
      pendingRoute = dragGoal;
      send(4, dragGoal.x, dragGoal.y);
    }
    dragGoal = null;
  },
  onCancelHold: () => stop(),
  onZoom: nextZoom => {
    if (view) view.zoom = nextZoom;
  },
});

const joyEl = $('touch-joystick');
const joyKnob = joyEl?.querySelector?.('.knob');
joystick = new VirtualJoystick({
  radius: 44,
  deadzone: 4,
  onMove: (vx, vy, moving) => {
    if (joyEl) {
      joyEl.style.transform = `translate(${joystick.baseOffset.x}px,${joystick.baseOffset.y}px)`;
    }
    if (joyKnob) {
      joyKnob.style.transform = `translate(${joystick.knobOffset.x}px,${joystick.knobOffset.y}px)`;
    }
    battlePanel?.cancelPendingApproach?.();
    dragGoal = pendingRoute = null;
    goal = null;
    if (!moving) send(0);
    else {
      const v = viewMove(view, vx, vy);
      send(1, v.x, v.y);
    }
  },
});

const padEl = $('touch-skill-pad');
skillPad = new MobileSkillPad({
  onAimChange: ({ slot, canceled }) => {
    const btn = padEl?.querySelector?.(`[data-pad-slot="${slot}"]`);
    btn?.classList?.toggle?.('canceling', canceled);
  },
  onCast: (slot, aim) => {
    const btn = padEl?.querySelector?.(`[data-pad-slot="${slot}"]`);
    btn?.classList?.remove?.('canceling');
    if (!battlePanel || !client?.ready) return;
    if (slot === 'attack') {
      const target = battlePanel.state?.targets.find(
        t => (battlePanel.vitalById?.get(t.id)?.health?.current ?? 0) > 0,
      );
      if (target) battlePanel.choose(target);
      return;
    }
    battlePanel.triggerSkillSlot?.(Number(slot), {
      smartCast: true,
      ownerSample: lastSample,
      drag: aim,
      view,
      remotes: metrics.remotes ?? [],
    });
  },
});

if (joyEl) {
  joyEl.addEventListener('pointerdown', e => {
    e.preventDefault();
    e.stopPropagation();
    sound?.unlock();
    if (joystick.pointerDown(e)) joyEl.setPointerCapture?.(e.pointerId);
  });
  joyEl.addEventListener('pointermove', e => joystick.pointerMove(e));
  joyEl.addEventListener('pointerup', e => joystick.pointerUp(e));
  joyEl.addEventListener('pointercancel', e => joystick.pointerCancel(e));
}

if (padEl) {
  for (const btn of padEl.querySelectorAll?.('[data-pad-slot]') ?? []) {
    btn.addEventListener('pointerdown', e => {
      e.preventDefault();
      e.stopPropagation();
      sound?.unlock();
      if (skillPad.pointerDown(btn.dataset.padSlot, e)) btn.setPointerCapture?.(e.pointerId);
    });
    btn.addEventListener('pointermove', e => skillPad.pointerMove(e));
    btn.addEventListener('pointerup', e => skillPad.pointerUp(e));
    btn.addEventListener('pointercancel', e => {
      btn.classList?.remove?.('canceling');
      skillPad.pointerCancel(e);
    });
  }
}

$('world').addEventListener('contextmenu', e => e.preventDefault());
$('world').addEventListener('pointerdown', e => {
  e.preventDefault();
  if (!view) return;
  if (gestures.pointerDown(e, view.zoom)) e.target.setPointerCapture?.(e.pointerId);
});
$('world').addEventListener('pointermove', e => gestures.pointerMove(e));
addEventListener('pointerup', e => gestures.pointerUp(e));
addEventListener('pointercancel', e => gestures.pointerCancel(e));
$('world').addEventListener(
  'wheel',
  e => {
    e.preventDefault();
    sound?.unlock();
    if (view) {
      view.zoom = Math.max(0.65, Math.min(2.5, view.zoom * (e.deltaY < 0 ? 1.1 : 1 / 1.1)));
    }
  },
  { passive: false },
);

addEventListener('compositionstart', () => keyboard.compositionStart());
addEventListener('compositionend', () => keyboard.compositionEnd());
addEventListener('keydown', e => {
  sound?.unlock();
  keyboard.keyDown(e, document.activeElement, performance.now());
});
addEventListener('keyup', e => keyboard.keyUp(e));
addEventListener('resize', syncViewportLayout);
addEventListener('blur', () => {
  suspendHeld();
  lifecycle('blur');
});
// A frozen mobile page can return through the history cache. Deduplicate
// overlapping events and keep a single animation loop and network session.
function visibility(next) {
  if (hidden===next) return;
  hidden = next;
  pacer.reset();
  sound?.setHidden(hidden);
  performanceCapture?.visibilityChanged(hidden);
  packetWorkMs = 0;
  if (view?.setHidden) view.setHidden(hidden);
  else view?.pauseMeasurements?.();
  continuousFrame = false;
  if (hidden) {
    client?.combatTiming?.suspend();
    loader?.release?.cancelPrefetch?.();
    travel.reset();
    suspendHeld();
  }
  else if (socket?.readyState === 1) send(3);
  refreshHealth?.();
  lifecycle('visibility');
}
document.addEventListener('visibilitychange', () => visibility(document.hidden));
addEventListener('pagehide', () => visibility(true));
addEventListener('pageshow', event => {
  if (event.persisted) {
    visibility(document.hidden);
    syncViewportLayout();
  }
});

$('stop').onclick = () => {
  sound?.unlock();
  sound?.play('ui');
  stop();
};
$('cancel').onclick = () => {
  sound?.unlock();
  sound?.play('ui');
  stop();
};
$('blocked').onclick = () => {
  sound?.unlock();
  sound?.play('ui');
  showBlocked = !showBlocked;
  $('blocked').textContent = showBlocked ? '隐藏阻挡' : '显示阻挡';
};
if ($('wasd-toggle')) {
  $('wasd-toggle').onclick = () => {
    sound?.unlock();
    sound?.play('ui');
    const next = !keyboard.wasdEnabled;
    keyboard.setWasdEnabled(next);
    $('wasd-toggle').textContent = next ? 'WASD：开' : 'WASD：关';
  };
}
if ($('smartcast-toggle')) {
  $('smartcast-toggle').onclick = () => {
    sound?.unlock();
    sound?.play('ui');
    const next = !keyboard.smartCastEnabled;
    keyboard.setSmartCastEnabled(next);
    $('smartcast-toggle').textContent = next ? '智能施法：开' : '智能施法：关';
  };
}
if ($('mute')) {
  $('mute').onclick = () => {
    sound?.unlock();
    const next = !(sound?.muted ?? false);
    sound?.setMuted(next);
    $('mute').textContent = next ? '音效：关' : '音效：开';
    if (!next) sound?.play('ui');
  };
}
if ($('hud-toggle')) {
  $('hud-toggle').onclick = () => {
    sound?.unlock();
    sound?.play('ui');
    hudCollapsed = !hudCollapsed;
    document.body.classList.toggle('hud-collapsed', hudCollapsed);
    $('hud-toggle').textContent = hudCollapsed ? '展开面板' : '收起面板';
  };
}
$('diagnostics').onclick = () => {
  sound?.unlock();
  sound?.play('ui');
  diagnostics = !diagnostics;
  if (!diagnostics) client?.combatTiming?.cancelFence();
  metricsAt = -Infinity;
  $('metrics').style.display = diagnostics ? 'block' : 'none';
  $('export').hidden = $('runtime-log').hidden = $('incident-pack').hidden = !diagnostics;
  if (!diagnostics) $('trace').hidden = true;
};
$('reconnect').onclick = () => {
  if (!client) return;
  sound?.unlock();
  sound?.play('ui');
  connect().catch(error);
};

globalThis.infiniteDiagnostics = () => ({
  transport: socket ? (socket.isWebTransport ? 'webtransport' : 'websocket') : null,
  motionPath: transport.diagnostics?.(socket) ?? null,
  performanceWindow: performanceCapture?.snapshot() ?? null,
  clientHealth: view?.health?.snapshot() ?? null,
  metrics,
  timing: timing(),
  loader: loader?.snapshot() ?? null,
  resourceSharing: loader?.delivery?.status() ?? null,
  sceneTravel: {...travel.stats},
  resourceBudget: view?.resourceBudget?.snapshot() ?? null,
  textureMemory: view?.memorySnapshot?.() ?? null,
  framePacing: pacer.snapshot(),
  combatTiming: client?.combatTiming?.snapshot() ?? null,
  audio: sound?.snapshot() ?? null,
  controls: {
    wasdEnabled: keyboard?.wasdEnabled ?? false,
    smartCastEnabled: keyboard?.smartCastEnabled ?? false,
    runMode: metrics.runMode,
  },
  environment: {
    userAgent: globalThis.navigator?.userAgent,
    hardwareConcurrency: globalThis.navigator?.hardwareConcurrency,
    devicePixelRatio: globalThis.devicePixelRatio,
    viewport: [globalThis.innerWidth, globalThis.innerHeight],
    compact: Boolean(document.body.classList?.contains?.('compact-hud')),
    hidden,
  },
  lastSample: lastSample
    ? {
        ...lastSample,
        tick: String(lastSample.tick),
        intent: String(lastSample.intent),
        epoch: String(lastSample.epoch),
      }
    : null,
  renderer: view
    ? {
        remoteAnimations: [...view.remoteAnimation].map(([id, a]) => ({
          id,
          moving: a.moving,
          angle: a.angle,
        })),
        failures: view.failures,
        qualityLevel: view.qualityLevel,
        cpuLimited: view.cpuLimited,
        renderScale: view.renderScale,
        decodedBytes: view.cache?.readyBytes ?? 0,
        textureBudget: view.cache?.maxBytes,
        uploadBudget: view.cache?.maxUploadBytesPerFrame,
        projection: view.ground ? '3d' : 'classic',
        actorLevels: view.actorBudget?.counts.slice(),
        actorUpdates: view.actorBudget?.updated,
        actorCulled: view.actorBudget?.culled,
        actorPostponed: view.actorBudget?.postponed,
        decorCandidates: view.decorCandidates,
        groundCandidates: view.groundCandidates,
        retiredTextures: view.cache?.retired,
        triangles: view.triangles,
        combat: view.combatStats,
        stream: view.stream && {started:view.stream.started,completed:view.stream.completed,
          failed:view.stream.failed, residentChunks:view.chunkCache?.cache.size ?? 0},
        loading: view.loading,
        queued: view.cache?.queuedCount ?? view.queue.length,
        textureBytes: view.textureBytes,
        evictions: view.evictions,
        evictedBytes: view.evictedBytes,
        culledCount: view.culledCount,
        drawCalls: view.drawCalls,
      }
    : null,
});

$('runtime-log').onclick = () => downloadSupport(false);
$('incident-pack').onclick = $('loading-incident').onclick = () => downloadSupport(true);
let loadingTimer, feedbackTimer;
function watchLoading() {
  clearTimeout(loadingTimer);
  const start=performance.now();
  $('loading-incident').hidden=true;
  loadingTimer=setTimeout(()=>{
    if ($('loading').style.display==='none') return;
    $('loading-incident').hidden=false;
    if (!document.hidden) runtimeLog.add('loading',{elapsedMs:performance.now()-start});
  },8000);
  loadingTimer?.unref?.();
}
function downloadSupport(incident) {
  runtimeLog.sample(pacer);
  const text=incident?runtimeLog.incidentBundle():runtimeLog.export();
  if (incident) {
    const feedback=$('incident-summary');
    feedback.textContent=incidentSummary(JSON.parse(text));
    feedback.hidden=false;
    clearTimeout(feedbackTimer);
    feedbackTimer=setTimeout(()=>{feedback.hidden=true},7000);
    feedbackTimer?.unref?.();
  }
  $('trace').value=text;
  $('trace').hidden=false;
  try {
    const link=document.createElement('a');
    link.href=URL.createObjectURL(new Blob([text],{type:'application/json'}));
    link.download=(incident?'infinite-incident-web-':'infinite-web-')+Date.now()+'.json';
    link.click();
    setTimeout(()=>URL.revokeObjectURL(link.href),30000);
  } catch { /* Copy the text in the panel on browsers without downloads. */ }
};

$('export').onclick = () => {
  $('trace').value = JSON.stringify(globalThis.infiniteDiagnostics());
  $('trace').hidden = false;
};

async function activateScene(bundle, generation, prepared, request = new AbortController()) {
  const activationStart=performance.now();
  scenePreparation = request;
  const nextScene = bundle.scene;
  nextScene.targetRadius = targetRadius(nextScene.targetRadius);
  const battle = nextScene.mode === 'battle';
  // Only reuse modules from an actual activation. Never import application
  // code speculatively. Panels and extensions are still per-scene instances.
  const path=battle ? nextScene.applicationModule || null : null;
  let modules=activeModules, instance=wasmInstance, geometry=bundle.geometry;
  if (!instance || !geometry || modules?.battle!==battle || modules.path!==path) {
    const [battleMod, { BattlePanel }, extension, wasm, preparedGeometry] = await Promise.all([
      battle ? import('./battle-client.mjs') : {},
      battle ? import('./battle-panel.mjs') : {},
      path ? import(path) : null,
      instance ?? WebAssembly.instantiate(wasmModule, {}),
      geometry ?? prepareScene(nextScene, {signal:request.signal}),
    ]);
    modules={battle,path,battleMod,BattlePanel,extension};
    instance=wasm;
    geometry=preparedGeometry;
  }
  if (generation !== connection || request.signal.aborted) return;
  if (view && Array.isArray(nextScene.preloadLabels) && nextScene.preloadLabels.length) {
    await view.prepareLabels(nextScene.preloadLabels, {signal:request.signal});
    if (generation !== connection || request.signal.aborted) return;
  }
  const {battleMod,BattlePanel,extension}=modules;
  if (!wasmInstance) wasmInstance = instance;
  if (battleMod?.applyMapDeltaToScene) applyMapDeltaFn = battleMod.applyMapDeltaToScene;

  const ClientType = battle ? battleMod.NativeBattleClient : NativeClient;
  let nextClient;
  if (client && client.constructor === ClientType && typeof client.resetMap === 'function') {
    client.resetMap(bundle.mapBuffer);
    nextClient = client;
  } else {
    nextClient = new ClientType(wasmInstance, bundle.mapBuffer);
  }

  const readAsset = loader.release?.read.bind(loader.release);
  if (view) {
    battlePanel?.dispose();
    battlePanel = null;
    $('destinations').replaceChildren();
    view.switchScene(nextScene, {geometry,keepWorldRenderer:view.worldRenderer?.reuseAcrossMaps===true});
    sound.setManifest(nextScene.sounds);
  } else {
    const restoring='正在恢复画面，请稍候…';
    const initialView = new SpriteView(
      $('world'),
      nextScene,
      nextScene.performanceCapture ? event => performanceCapture?.upload(event) : null,
      {readAsset, assetVersion:loader.release?.version, warmAsset:loader.release?.warm?.bind(loader.release),
        onContextLost(v) {
          if (!v.worldRenderer) {
            suspendHeld();
            if (!$('error').textContent) $('error').textContent=restoring;
          }
          continuousFrame=false;
        },
        onContextRestored() {
          if ($('error').textContent===restoring) $('error').textContent='';
          continuousFrame=false;
        },
        onContextError:()=>error('画面恢复失败，请重新打开页面。'),
      },
      {prepared, geometry},
    );
    if (Array.isArray(nextScene.preloadLabels)) {
      await initialView.prepareLabels(nextScene.preloadLabels, {signal:request.signal});
      if (generation !== connection) return;
    }
    view = initialView;
    view.setHidden?.(hidden);
    travel.budget = view.resourceBudget;
    sound = new SoundScheduler({ soundManifest: nextScene.sounds ?? null, fetchArrayBuffer:readAsset });
    if (hidden) sound.setHidden(true);
  }

  activeModules=modules;
  scene = nextScene;
  pacer.reset();
  if (loader.release && !hidden) {
    // Reuse the same verified bytes for GPU textures, audio and custom views.
    const hints = Array.isArray(scene.preloadAssets) ? scene.preloadAssets : [];
    void loader.release.prefetch(hints,undefined,view.resourceBudget);
  }
  client = nextClient;
  if (battle) client.onCombatConfirm=row=>runtimeLog.combat(row);
  worldInteraction.setView(view);
  lastSample = null;
  smartCursor.clear();
  primaryHold.clear();
  metrics.remotes = [];
  $('title').textContent = `无限引擎 · ${scene.name}`;
  destinations();
  if (performanceButton) $('destinations').append(performanceButton);
  if (battle) {
    const cast=sent=>{
      if (sent) loader.delivery?.combat();
      return Boolean(sent);
    };
    nextScene.castHandlers = {
      castPoint: (skillId, aimX, aimY, flags = 0) =>
        cast(client?.castPoint?.(socket, skillId, aimX, aimY, us(), flags)),
      castDirection: (skillId, dx, dy, flags = 0) =>
        cast(client?.castDirection?.(socket, skillId, dx, dy, us(), flags)),
      castEntity: (skillId, target, flags = 0) =>
        cast(client?.castEntity?.(socket, skillId, target, us(), flags)),
      chargeSkill: (skillId, phase, aimX, aimY, flags = 0) =>
        cast(client?.chargeSkill?.(socket, skillId, phase, aimX, aimY, us(), flags)),
      requestVariableApplication,
    };
    battlePanel = new BattlePanel(
      client,
      target => {
        gestures?.pointerCancel();
        dragGoal = pendingRoute = null;
        goal = null;
        return send(5, target.index, target.generation);
      },
      () => send(6),
      scene,
      (kind, x, y) => send(kind, x, y),
      navigate,
      requestApplication,
      sound,
    );
    if (extension?.createApplicationExtension) {
      battlePanel.attachExtension(
        extension.createApplicationExtension({
          view,
          client,
          battlePanel,
          scene,
          requestApplication,
          requestVariableApplication,
          buildTower,
          hintScene: (mapId,landing) => scene===nextScene && hintScene(mapId,landing),
          navigate,
          sound,
          readAsset,
        }),
      );
    }
    globalThis.infiniteBattleDiagnostics = () => battlePanel?.snapshot() ?? null;
  }
  syncViewportLayout();
  runtimeLog.add('scene',{is3d:Number(!!view.ground),elapsedMs:performance.now()-activationStart});
}

async function assetOptions() {
  const assetPin=document.querySelector?.('meta[name="infinite-assets"]')?.content ?? null;
  const policy=document.querySelector?.('meta[name="infinite-delivery"]')?.content;
  const delivery=assetPin && policy ? await import('./delivery.mjs').then(m=>m.playerDelivery(policy)) : null;
  delivery?.connecting();
  return {assetPin,delivery};
}

watchLoading();
try {
  loader = new StagedResourceLoader({
    ...await assetOptions(),
    onProgress: p => {
      if ($('loading').style.display !== 'none') {
        $('loading').textContent = `正在加载资源 (${p.completedItems}/${p.totalItems})…`;
      }
    },
  });
  const [module, prepared] = await Promise.all([
    loader.loadBootBundle({onScene:stageDestination}).then(bundle => {
      boot = bundle;
      return WebAssembly.compile(bundle.wasmBuffer);
    }),
    SpriteView.prepare($('world'),undefined,{primeSurface:true}),
  ]);
  wasmModule = module;
  await activateScene(boot, connection, prepared);
  // Boot placements can be edited by live updates. Rebuild them on a return.
  delete boot.geometry;
  activeMapId = boot.scene.mapId;
  refreshHealth = attachHealth($('health-check'),view,suspendHeld);
  if (scene.performanceCapture) {
    const { PerformanceWindow } = await import('./performance-window.mjs');
    performanceCapture = new PerformanceWindow({ ...scene.performanceCapture, hidden });
    performanceCapture.observeBrowser();
    performanceButton = document.createElement('button');
    performanceButton.textContent = '开始性能采样';
    performanceButton.id = 'performance-start';
    performanceButton.onclick = () => {
      if (!client.ready || performanceCapture.startAt !== null) return;
      performanceCapture.start();
      performanceButton.disabled = true;
      performanceButton.textContent = '性能采样中';
      dispatchEvent(
        new CustomEvent('infinite-performance-start', {
          detail: {
            at: performanceCapture.startAt,
            warmupMs: performanceCapture.warmupMs,
            durationMs: performanceCapture.durationMs,
          },
        }),
      );
    };
    $('destinations').append(performanceButton);
  }
  const initVp = classifyViewport(globalThis.innerWidth, globalThis.innerHeight);
  if (initVp.hudCollapsedDefault && $('hud-toggle')) {
    $('hud-toggle').click();
  }
  startFrameLoop(pacer,draw,globalThis,()=>client?.ready && !hidden && !!view && !view.contextLost);
  await connect();
} catch (e) {
  clearTimeout(loadingTimer);
  $('loading-incident').hidden=false;
  $('loading').textContent = '启动失败：' + e.message;
  error(e);
}
