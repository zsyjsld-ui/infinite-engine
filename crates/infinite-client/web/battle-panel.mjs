// Presentation & classic retro 2.5D interaction arbitration only.
// The shared Rust/WASM receiver supplies all authoritative health, phases and feedback.
// Coalesces ITB2 batches into a single battleState() unpack, uses O(1) entity Maps,
// preserves non-combat NPCs & appearing summons, renders owner HP & floating numbers,
// and arbitrates 5-stage primary interactions + Q~Y hotbar / SmartCast / approach-pickup.

import { actorDistanceSquared } from './ground-view.mjs';
import { BattlePresentation } from './battle-presentation.mjs';
import {
  decodeAppearances,
  decodeGroundDrops,
  pickGroundDrop,
  pickWorldStall,
} from './sprite-geometry.mjs';

const phases = [
  '待命',
  '追击中',
  '等待路线',
  '攻击前摇',
  '攻击间隔',
  '无法接近',
  '目标已失效',
  '已取消攻击',
  '已倒下',
  '等待施法容量',
  '容量等待超时',
];

const HOTBAR_KEYS = ['Q', 'W', 'E', 'R', 'T', 'Y'];

export function arbitratePrimaryOrder({
  stallHit = null,
  peacefulPlayerHit = null,
  dropHit = null,
  npcOrPortalHit = null,
  primedSkillId = null,
  hostileTargetHit = null,
  directionalSlash = false,
  ctrlHeld = false,
} = {}) {
  if (stallHit) return { stage: 'stall', target: stallHit, combat: false };
  if (peacefulPlayerHit && !ctrlHeld && primedSkillId == null) {
    return { stage: 'whisper', target: peacefulPlayerHit, combat: false };
  }
  if (dropHit) return { stage: 'pickup', target: dropHit, combat: false };
  if (npcOrPortalHit && primedSkillId == null) {
    return { stage: 'interact', target: npcOrPortalHit, combat: false };
  }
  if (primedSkillId != null) {
    return { stage: 'skill', skillId: primedSkillId, target: hostileTargetHit, combat: true };
  }
  if (hostileTargetHit) {
    return { stage: 'attack', target: hostileTargetHit, combat: true };
  }
  if (directionalSlash) {
    return { stage: 'slash', combat: true };
  }
  return null;
}

export class BattlePanel {
  constructor(
    client,
    attack,
    cancel,
    scene = {},
    control = () => false,
    navigate = () => false,
    requestApplication = () => false,
    sound = null,
  ) {
    this.styles = [];
    this.control = control;
    this.navigate = navigate;
    this.requestApplication = requestApplication;
    this.sound = sound;
    this.extension = null;

    this.componentData = { sampleMs: 0, rows: [], actors: [] };
    this.actors = new Map();
    this.appearances = new Map();
    this.appearingSummons = new Set();
    this.vitalById = new Map();
    this.groundDrops = [];
    this.componentAt = 0;

    this.presentation = new BattlePresentation();
    this.scene = scene;
    this.client = client;
    this.attack = attack;
    this.cancel = cancel;
    this.state = null;
    this.selected = null;
    this.whisperTarget = null;
    this.contextMenuTarget = null;
    this.selectedSkillId = null;
    this.hotbarSkillIds = [];
    this.selfCastSkills = new Set([3, 4, 6]);
    this.repeatableSkills = new Set([1, 5, 1011]);
    this.pendingApproach = null;

    this.onWhisperTarget = scene.onWhisperTarget ?? null;
    this.onContextMenu = scene.onContextMenu ?? null;
    this.onInteract = scene.onInteract ?? null;
    this.onDirectionalSlash = scene.onDirectionalSlash ?? null;
    this.castHandlers = scene.castHandlers ?? null;

    this.events = [];
    this.privateDeltas = [];
    this.labels = new Map();
    this.ownerLabel = null;
    this.dropLabels = new Map();
    this.buttons = new Map();
    this.hits = 0;
    this.lastUpdateAt = 0;
    this.battleStateCalls = 0;
    this.worldOverlay = {
      selectedTargetId: null,
      shields: new Map(),
      flights: [],
      bars: [],
      labels: [],
      vfx: [],
      stalls: [],
      expressions: [],
    };
    this.pendingHitFlashIds = [];

    document.title = '无限引擎 · 基础战斗体验';
    const headerSmall = document.querySelector('header small');
    if (headerSmall) headerSmall.textContent = '隔离候选 · 合成目标 · 原图战斗';

    const layers = document.createElement('style');
    layers.textContent = 'header.panel,nav.panel,#error,#metrics{z-index:2}#loading{z-index:5}';
    document.head.append(layers);
    this.styles.push(layers);

    const style = document.createElement('style');
    style.textContent = `#battle-panel{position:fixed;right:18px;bottom:18px;width:300px;max-height:50vh;overflow:auto;z-index:2}#battle-panel h2{font-size:16px;margin:0 0 8px}.battle-targets{display:flex;gap:6px;flex-wrap:wrap;margin:8px 0}.battle-log{font-size:12px;color:#b9ccb8;line-height:1.6;white-space:pre-line}.battle-label span{white-space:pre-line}.battle-label{position:fixed;pointer-events:none;transform:translate(-50%,-100%);color:#fff5c9;text-shadow:0 1px 2px #000;font:12px system-ui;text-align:center;min-width:70px}.ground-drop-label{position:fixed;pointer-events:none;transform:translate(-50%,-100%);color:#ffe694;background:#101c15b8;padding:1px 5px;border-radius:4px;border:1px solid #ffd57355;font:11px system-ui;white-space:nowrap;z-index:1}.battle-bar{height:5px;background:#251b1b;border:1px solid #ecd9b566;margin:3px 0}.battle-bar i{display:block;height:100%;background:#6dbf6e}button:disabled{opacity:.4;cursor:default}.skill-buttons button.primed{border-color:#ffd573;background:#4b6845;box-shadow:0 0 6px #ffd57366}`;
    document.head.append(style);
    this.styles.push(style);

    this.panel = document.createElement('section');
    this.panel.id = 'battle-panel';
    this.panel.className = 'panel';
    this.panel.innerHTML =
      '<h2>基础战斗体验</h2><small>右键地面移动/点人菜单；左键摊位/私聊/走近拾取/交互/攻击；Q~Y技能，1~6快捷，Shift走跑，Ctrl强攻。</small><div class="battle-targets"></div><button class="cancel-attack">取消攻击</button><p class="battle-state">等待战斗状态…</p><div class="battle-log"></div>';
    document.body.append(this.panel);
    this.panel.querySelector('.cancel-attack').onclick = () => {
      this.sound?.play('ui');
      this.selectedSkillId = null;
      this.pendingApproach = null;
      cancel();
    };

    this.flightLabels = new Map();
    this.shieldLabels = new Map();
    this.overlay = document.createElement('div');
    document.body.append(this.overlay);

    const effects = document.createElement('style');
    effects.textContent =
      '.battle-damage{position:absolute;left:50%;top:-12px;color:#ffd36b;font:bold 20px system-ui;white-space:nowrap}.battle-progress{height:7px;background:#26382c;border-radius:4px;overflow:hidden}.battle-progress i{display:block;height:100%;background:#f1c56a;transform-origin:left;transform:scaleX(0)}.battle-batch{color:#f1cf83;min-height:20px}@media(max-width:768px){#battle-panel{bottom:64px;right:8px;width:240px;max-height:42vh;font-size:12px}}';
    document.head.append(effects);
    this.styles.push(effects);

    const progress = document.createElement('div');
    progress.innerHTML = '<div class="battle-progress" aria-label="前摇进度"><i></i></div><p class="battle-batch"></p>';
    this.panel.insertBefore(progress, this.panel.querySelector('.battle-log'));

    if (scene.abilities) {
      const section = document.createElement('div');
      section.className = 'ability-panel';
      section.innerHTML =
        '<p class="resource-state">精力同步中…</p><div class="skill-buttons"></div><p class="buff-state"></p><div class="buff-buttons"></div><small>Q~Y 技能栏（默认点选目标/开启智能施法直放）· 1~6 快捷物品栏。</small>';
      this.panel.insertBefore(section, this.panel.querySelector('.battle-state'));

      const skillDefs = [
        [1, '单体 · 5精力'],
        [2, '范围 · 20精力'],
        [3, '训练增益 · 15精力'],
        ...(scene.ordnance
          ? [
              [4, '吸收盾 · 10精力'],
              [5, '直线弹道 · 5精力'],
              [6, '法力盾 · 10精力'],
            ]
          : []),
        ...(scene.statuses
          ? [
              [11, '范围灼烧 · 10精力'],
              [12, '中毒弹 · 10精力'],
            ]
          : []),
        ...(scene.controls
          ? [
              [13, '范围眩晕 · 8精力'],
              [14, '冻结弹 · 8精力'],
              [15, '麻痹 · 8精力'],
            ]
          : []),
        ...(scene.patterns
          ? [
              [7, '穿透 · 9精力'],
              [8, '三连发 · 9精力'],
              [9, '落点爆炸 · 12精力'],
              [10, '扇射 · 9精力'],
            ]
          : []),
      ];

      skillDefs.forEach(([id, name], idx) => {
        if (idx < 6) this.hotbarSkillIds.push(id);
        const hotkey = idx < 6 ? `[${HOTBAR_KEYS[idx]}] ` : '';
        const button = document.createElement('button');
        button.dataset.skill = id;
        button.dataset.label = hotkey + name;
        button.textContent = hotkey + name;
        button.onclick = () => {
          this.sound?.play('ui');
          this.selectedSkillId = null;
          control(7, id, 0);
        };
        section.querySelector('.skill-buttons').append(button);
      });
    }

    if (scene.abilities && scene.treatments) {
      if (!Array.isArray(scene.treatments) || scene.treatments.length > 32) {
        throw Error('Invalid treatment presentation catalog');
      }
      const ids = new Set();
      for (const { id, label } of scene.treatments) {
        if (!Number.isInteger(id) || id < 16 || id > 65535 || ids.has(id) || typeof label !== 'string' || label.length > 80) {
          throw Error('Invalid treatment presentation');
        }
        ids.add(id);
        this.selfCastSkills.add(id);
        if (this.hotbarSkillIds.length < 6) this.hotbarSkillIds.push(id);
        const button = document.createElement('button');
        button.dataset.skill = id;
        button.dataset.label = label;
        button.dataset.treatment = '1';
        button.textContent = label;
        button.hidden = true;
        button.disabled = true;
        button.onclick = () => {
          this.sound?.play('ui');
          this.selectedSkillId = null;
          control(7, id, 0);
        };
        this.panel.querySelector('.skill-buttons').append(button);
      }
    }

    if (scene.ordnance) {
      const s = document.createElement('style');
      s.textContent =
        '.battle-flight{position:fixed;pointer-events:none;width:14px;height:7px;border-radius:50%;background:#ffce58;box-shadow:0 0 9px #ff9020;z-index:1}.battle-shield{position:fixed;pointer-events:none;width:42px;height:62px;border:2px solid #6ad9ff;border-radius:50%;transform:translate(-50%,-100%);box-shadow:0 0 7px #5b9deb;z-index:1}.battle-shield span{position:absolute;left:44px;top:12px;white-space:nowrap;color:#8be8ff;font:12px system-ui}';
      document.head.append(s);
      this.styles.push(s);
    }
    if (scene.patterns) {
      const s = document.createElement('style');
      s.textContent =
        '.battle-blast{position:fixed;pointer-events:none;box-sizing:border-box;border:3px solid #ffd573;border-radius:50%;background:#ff9f3030;box-shadow:0 0 16px #ffb030;z-index:1}#battle-panel{width:340px;max-height:78vh}.skill-buttons{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:3px}.skill-buttons button{padding:6px 4px;font-size:12px}@media(max-width:768px){#battle-panel{width:250px}}';
      document.head.append(s);
      this.styles.push(s);
    }
    if (scene.battleDemo) {
      document.title = '无限引擎 · 范围战斗体验';
      this.panel.querySelector('h2').textContent = '范围攻击 · 训练场';
      this.panel.querySelector('small').textContent = scene.battleDemo.instructions;
      if (headerSmall) headerSmall.textContent = '隔离体验 · 合成训练目标 · 600ms前摇 / 1000ms冷却';
    }
    if (scene.abilities) {
      const compact = document.createElement('style');
      compact.textContent = '#battle-panel{max-height:72vh}#battle-panel .battle-log{max-height:70px;overflow:auto}.ability-panel button{margin:2px 0}';
      document.head.append(compact);
      this.styles.push(compact);
      document.title = scene.statuses
        ? '无限引擎 · 命中状态体验'
        : scene.patterns
          ? '无限引擎 · 弹道组合体验'
          : scene.ordnance
            ? '无限引擎 · 护盾与弹道体验'
            : '无限引擎 · 技能与状态体验';
      this.panel.querySelector('h2').textContent = scene.statuses
        ? '灼烧 / 中毒 · 命中状态'
        : scene.patterns
          ? '穿透 / 多弹 / 爆炸'
          : scene.ordnance
            ? '护盾与弹道 · 训练场'
            : '技能与状态 · 训练场';
      if (headerSmall) {
        headerSmall.textContent = scene.ordnance
          ? '隔离体验 · 原图 · 权威护盾 / 弹道'
          : '隔离体验 · 原图 · 权威资源 / 技能 / Buff';
      }
    }
    if (scene.monsters) {
      document.title = '无限引擎 · 自主怪物体验';
      this.panel.querySelector('h2').textContent = '感知 / 仇恨 / 自主战斗';
      if (headerSmall) headerSmall.textContent = '隔离体验 · 原图 · 自主怪物 / 训练恢复';
    }
    if (scene.lifecycle) {
      document.title = '无限引擎 · 自然群刷新体验';
      this.panel.querySelector('h2').textContent = '出生群 / 尸体 / 刷新';
    }
    if (scene.controls) {
      document.title = '无限引擎 · 控制效果体验';
      this.panel.querySelector('h2').textContent = '眩晕 / 冻结 / 麻痹';
    }
    if (scene.counterControl) {
      document.title = '无限引擎 · 受控移动体验';
      this.panel.querySelector('h2').textContent = '控制与受控移动';
    }
  }

  dispose() {
    this.extension?.dispose?.();
    this.panel.remove();
    this.overlay.remove();
    for (const style of this.styles) style.remove();
  }

  attachExtension(ext) {
    this.extension = ext;
  }

  serverNow(now = performance.now()) {
    if (!this.componentAt) return this.componentData.sampleMs;
    return this.componentData.sampleMs + Math.max(0, now - this.componentAt);
  }

  // O(1) visibility check: preserves non-combatant NPCs, 5s appearing summons,
  // and newly entered IS actors whose IC vital packet arrives on the next tick!
  remoteVisible(remote) {
    if (!remote) return false;
    if (this.appearingSummons.has(remote.id)) return true;
    const actor = this.actors.get(remote.id);
    if (actor?.kind === 'player' && !actor.online) return false;
    const vital = this.vitalById.get(remote.id);
    if (vital !== undefined) {
      if (vital.health) return true;
      // Non-combatant NPCs have no health component in IC; keep them visible!
      return actor?.kind === 'npc';
    }
    return true;
  }

  prepareRemotes(remotes) {
    for (const r of remotes) {
      if (this.appearingSummons.has(r.id)) {
        r.opacity = 0.4;
      }
    }
  }

  formatDropLabel(drop) {
    if (this.extension?.formatDropLabel) return this.extension.formatDropLabel(drop);
    return drop.definition === 0 ? `金币 ×${drop.count}` : `物品#${drop.definition} ×${drop.count}`;
  }

  // Coalesce an ITB2 tick bundle so battleState() is unpacked AT MOST ONCE per packet!
  receiveBatch(updates) {
    if (!updates?.length) return;
    if (updates.length === 1) {
      this.receive(updates[0]);
      return;
    }
    let needStateSync = false;
    const mergedEvents = [];
    for (const update of updates) {
      if (update.result === 1) {
        this.#resetSessionState();
      }
      if (update.result === 11) {
        this.#syncComponentReplica();
      }
      if ([1, 2, 3, 8, 9, 11].includes(update.result)) {
        needStateSync = true;
      }
      if (update.events?.length) {
        mergedEvents.push(...update.events);
      }
      if (update.rejected) {
        this.#applyRejection(update.rejected);
      }
      if (update.result === 16 && update.privateDelta) {
        this.#recordPrivateDelta(update.privateDelta);
      }
    }
    if (needStateSync) {
      this.#syncBattleState(mergedEvents);
    }
    if (mergedEvents.length) {
      this.#appendCombatEvents(mergedEvents);
    }
    for (const update of updates) {
      this.extension?.receive?.(update, this);
    }
  }

  receive(update) {
    if (update.result === 1) {
      this.#resetSessionState();
    }
    if (update.result === 11) {
      this.#syncComponentReplica();
    }
    if ([1, 2, 3, 8, 9, 11].includes(update.result)) {
      this.#syncBattleState(update.events ?? []);
    }
    if (update.events?.length) {
      this.#appendCombatEvents(update.events);
    }
    if (update.rejected) {
      this.#applyRejection(update.rejected);
    }
    if (update.result === 16 && update.privateDelta) {
      this.#recordPrivateDelta(update.privateDelta);
    }
    this.extension?.receive?.(update, this);
  }

  #recordPrivateDelta(delta) {
    this.privateDeltas.push(delta);
    if (this.privateDeltas.length > 32) this.privateDeltas.shift();
    this.extension?.receivePrivateDelta?.(delta, this);
  }

  // Row membership is snapshot data. Positions, HP and countdowns are
  // sampled at render time, including when two snapshots share a timestamp.
  #componentIndex() {
    const owner = this.state?.owner.id;
    const rows = this.componentData.rows;
    const old = this.rowIndex;
    if (old && old.owner === owner && old.rows === rows && old.size === rows.length) return old;
    const index = {owner, rows, size: rows.length, byEntity: new Map(), ordnance: [],
      buffs: [], skills: new Map(), resource: null, shield: null};
    for (const row of rows) {
      if (row.kind === 7 || row.kind === 8) index.ordnance.push(row);
      if (row.entity === owner) {
        if (row.kind === 3 && !index.skills.has(row.instance)) index.skills.set(row.instance, row);
        if (row.kind === 5 && row.instance === 1) index.resource ??= row;
        if (row.kind === 7) index.shield ??= row;
      }
      if (row.kind !== 2) continue;
      const type = row.words[6];
      if (type === 0) index.buffs.push(row);
      if (type !== 1 && !(type >= 5 && type <= 9)) continue;
      let group = index.byEntity.get(row.entity);
      if (!group) index.byEntity.set(row.entity, group = {statuses: [], controls: []});
      (type === 1 ? group.statuses : group.controls).push(row);
    }
    return this.rowIndex = index;
  }

  #resetSessionState() {
    this.rowIndex = null;
    this.componentData = { sampleMs: 0, rows: [], actors: [] };
    this.actors.clear();
    this.appearances.clear();
    this.appearingSummons.clear();
    this.vitalById.clear();
    this.groundDrops = [];
    this.privateDeltas = [];
    this.componentAt = 0;
    this.selectedSkillId = null;
    this.pendingApproach = null;
    this.worldOverlay.selectedTargetId = null;
    this.worldOverlay.shields.clear();
    this.worldOverlay.flights.length = 0;
    this.worldOverlay.bars.length = 0;
    this.worldOverlay.labels.length = 0;
    this.worldOverlay.vfx.length = 0;
    this.worldOverlay.stalls.length = 0;
    this.worldOverlay.expressions.length = 0;
    this.pendingHitFlashIds.length = 0;
    this.presentation.reset();
    this.personalWindup = false;
    this.events = [];
    this.hits = 0;
    this.selected = null;
    for (const b of this.buttons.values()) b.remove();
    this.buttons.clear();
    this.panel.querySelector('.battle-log').textContent = '';
  }

  #syncComponentReplica() {
    const next = this.client.components();
    if (next.sampleMs !== this.componentData.sampleMs || !this.componentAt) {
      this.componentAt = performance.now();
    }
    this.componentData = next;
    this.rowIndex = null;
    this.actors.clear();
    this.appearingSummons.clear();
    for (const actor of next.actors) {
      this.actors.set(actor.entity, actor);
      if (actor.kind === 'summon' && actor.phase === 'appearing') {
        this.appearingSummons.add(actor.entity);
      }
    }
    this.appearances = decodeAppearances(next.rows);
    this.groundDrops = decodeGroundDrops(next.rows);
  }

  #syncBattleState(events) {
    this.state = this.client.battleState();
    this.battleStateCalls++;
    this.lastUpdateAt = performance.now();
    this.vitalById.clear();
    this.personalWindup = false;
    const owner=this.state.owner.id;
    for (const v of this.state.vitals) {
      if (v.windup && (v.id===owner || v.windup.target===owner)) this.personalWindup=true;
      this.vitalById.set(v.id, v);
    }

    const liveTargets = new Set(this.state.targets.map(t => t.id));
    for (const [id, button] of this.buttons) {
      if (!liveTargets.has(id)) {
        button.remove();
        this.buttons.delete(id);
        this.labels.get(id)?.remove();
        this.labels.delete(id);
        if (this.selected === id) this.selected = null;
      }
    }
    for (const target of this.state.targets) {
      let button = this.buttons.get(target.id);
      if (!button) {
        button = document.createElement('button');
        button.onclick = () => this.choose(target);
        this.panel.querySelector('.battle-targets').append(button);
        this.buttons.set(target.id, button);
      }
      const actor = this.actors.get(target.id);
      const nextText =
        actor?.kind === 'player'
          ? '附近玩家'
          : actor?.kind === 'summon'
            ? '召唤兽'
            : (this.scene.battleDemo?.labels?.[actor?.ordinal ?? this.buttons.size - 1] ?? '目标');
      if (button.textContent !== nextText) button.textContent = nextText;
      const vital = this.vitalById.get(target.id);
      button.disabled = !vital?.health?.current;
      button.title = vital ? '点击追击并攻击' : '目标不在可见范围';
    }
    this.presentation.receive(this.state, events, this.lastUpdateAt);
  }

  #appendCombatEvents(events) {
    const now = performance.now();
    for (const e of events) {
      this.events.push(e);
      if (e.kind === 3 || e.kind === 5) {
        this.hits++;
        if (e.a > 0 && e.target) this.pendingHitFlashIds.push({ id: e.target, at: now });
      }
      if (e.kind === 1) this.sound?.play('cast', now);
      else if (e.kind === 3) this.sound?.play('hit', now);
      else if (e.kind === 5) this.sound?.play('reflect', now);
      else if (e.kind === 8) this.sound?.play('heal', now);
    }
    if (this.events.length > 24) this.events.splice(0, this.events.length - 24);
    this.panel.querySelector('.battle-log').textContent = this.events
      .slice(-6)
      .map(e => {
        const who =
          e.target === this.state?.owner.id
            ? '你'
            : (this.buttons.get(e.target)?.textContent ?? '角色');
        const detail =
          e.kind === 1
            ? '开始前摇'
            : e.kind === 2
              ? '已取消前摇'
              : e.kind === 3 || e.kind === 5
                ? `${e.kind === 5 ? '反伤 ' : ''}${e.a === 0 ? '护盾吸收' : '−' + e.a}，${e.b === 0 ? '倒下' : `剩余 ${e.b}`}`
                : e.kind === 8
                  ? `治疗 +${e.a}，生命 ${e.b}`
                  : e.kind === 6
                    ? (['减速', '冻结', '眩晕', '麻痹', '石化'][e.controlKind] ?? '控制') + '生效'
                    : e.kind === 7
                      ? (['减速', '冻结', '眩晕', '麻痹', '石化'][e.controlKind] ?? '控制') + '结束'
                      : '结束追击';
        return `${(e.ms / 1000).toFixed(2)}s  ${who} · ${detail}`;
      })
      .join('\n');
  }

  #applyRejection(rejected) {
    this.sound?.play('error');
    this.panel.querySelector('.battle-log').textContent =
      rejected.reason === 2
        ? '受控制中，暂时无法移动或发起攻击。'
        : '操作未生效：目标、精力、冷却或前摇条件不满足。';
  }

  cancelPendingApproach() {
    this.pendingApproach = null;
  }

  #beginApproach(task, ownerSample) {
    this.pendingApproach = null;
    const trigger = { x: task.x, y: task.y };
    if (!this.navigate(task.target?.stopUnits ?? trigger, task.radiusUnits, trigger)) return false;
    this.pendingApproach = {
      ...task, epoch: ownerSample?.epoch, expires: performance.now() + 30000,
    };
    return true;
  }

  // Triggered on each sample tick so walk-to-pickup & walk-to-NPC/portal fire
  // automatically once the authoritative position reaches interaction range!
  tickApproach(ownerSample, remotes) {
    const task = this.pendingApproach;
    if (!task) return false;
    if (!ownerSample || !this.client.ready || performance.now() >= task.expires ||
        (task.epoch != null && task.epoch !== ownerSample.epoch) ||
        (task.kind === 'pickup' && !this.groundDrops.some(d => d.dropId === task.dropId)) ||
        this.vitalById.get(this.state?.owner?.id)?.health?.current === 0) {
      this.cancelPendingApproach();
      return false;
    }
    if (task.target?.kind === 'npc' && remotes) {
      const live = remotes.find(r => r.id === task.target.id);
      if (!live) { this.cancelPendingApproach(); return false; }
      task.x = Math.round(live.x * 16);
      task.y = Math.round(live.y * 16);
    }
    if (task.kind === 'stall') {
      const live = this.#findStallAt(task.hitPoint, remotes ?? []);
      const key = s => s.stallId ?? s.id ?? s;
      if (!live || key(live) !== key(task.target) || live.x !== task.target.x || live.y !== task.target.y) {
        this.cancelPendingApproach();
        return false;
      }
      task.target = live;
    }
    if (task.target?.kind === 'portal' &&
        (task.target.portal.policyClosed || !this.scene.portals?.includes(task.target.portal))) {
      this.cancelPendingApproach();
      return false;
    }
    const auth = ownerSample.authority ?? ownerSample.logical;
    if (!auth) return false;
    const dx = task.x - auth.x;
    const dy = task.y - auth.y;
    if (dx * dx + dy * dy > task.radiusUnits * task.radiusUnits) {
      if (!ownerSample.pending && [3, 4, 5, 6].includes(ownerSample.authorityPhase)) this.cancelPendingApproach();
      return false;
    }

    this.pendingApproach = null;
    if (task.kind === 'pickup') {
      const stillThere = this.groundDrops.some(d => d.dropId === task.dropId);
      if (!stillThere || task.dropId <= 0) return false;
      this.sound?.play('pickup');
      return Boolean(this.requestApplication(7, task.dropId));
    }
    if (task.kind === 'stall') {
      this.extension?.onOpenStall?.(task.target);
      this.onInteract?.({ kind: 'stall', target: task.target });
      return true;
    }
    if (task.kind === 'interact') {
      this.onInteract?.(task.target);
      return true;
    }
    return false;
  }

  #dispatchConfiguredSkill(skillId, { worldPoint = null, target = null, ownerSample = null } = {}) {
    const mode = this.scene.skillModes?.[skillId] ?? null;
    const handlers = this.castHandlers;
    if (mode && handlers) {
      if (mode === 'point' && worldPoint && handlers.castPoint) {
        return handlers.castPoint(skillId, Math.round(worldPoint.x * 16), Math.round(worldPoint.y * 16));
      }
      if (mode === 'direction' && worldPoint && handlers.castDirection) {
        const auth = ownerSample?.authority ?? ownerSample?.logical;
        if (!auth || (worldPoint.y * 16 === auth.y && worldPoint.x * 16 === auth.x)) return false;
        const angle = Math.atan2(worldPoint.y * 16 - auth.y, worldPoint.x * 16 - auth.x);
        const dx = Math.round(Math.cos(angle) * 32767);
        const dy = Math.round(Math.sin(angle) * 32767);
        if (dx || dy) return handlers.castDirection(skillId, dx, dy);
      }
      if (mode === 'entity' && target && handlers.castEntity) {
        return handlers.castEntity(skillId, target);
      }
      if (['point', 'direction', 'entity'].includes(mode)) return false;
    }
    return this.control(7, skillId, 0);
  }

  // Q/W/E/R/T/Y 6-slot skill bar handler supporting both classic select-then-click
  // and SmartCast (immediate cast toward SmartCastCursor world point + hold repeat).
  triggerSkillSlot(slotIndex, {
    smartCast = false, worldPoint = null, remotes = [], ownerSample = null,
    currentOwner = () => ownerSample, drag = null, view = null,
  } = {}) {
    if (!this.client.ready || slotIndex < 0 || slotIndex >= 6) return null;
    const skillId = this.hotbarSkillIds[slotIndex];
    if (skillId === undefined) return null;
    const ownerId = this.state?.owner.id;
    const synced = this.componentData.rows.find(
      r => r.entity === ownerId && r.kind === 3 && r.instance === skillId,
    );
    if (this.scene.abilities && !synced) return null;
    this.cancelPendingApproach();

    if (this.selfCastSkills.has(skillId)) {
      this.selectedSkillId = null;
      this.sound?.play('ui');
      this.control(7, skillId, 0);
      return null;
    }

    if (smartCast) {
      this.selectedSkillId = null;
      if (drag?.draggedAim) {
        const origin = ownerSample?.authority ?? ownerSample?.logical;
        if (!origin || !Number.isFinite(drag.angle) || !Number.isFinite(drag.dragRatio)) return null;
        const dx = Math.cos(drag.angle), dy = Math.sin(drag.angle);
        const axis = view?.groundDirection ? view.groundDirection(dx, dy) : { x: dx, y: dy };
        if (!axis || !Number.isFinite(axis.x) || !Number.isFinite(axis.y)) return null;
        const range = this.scene.skillRangePx?.[skillId] ?? 160;
        const distance = range * Math.max(0, Math.min(1, drag.dragRatio));
        if (!(distance > 0 && Number.isFinite(distance))) return null;
        worldPoint = { x: origin.x / 16 + axis.x * distance, y: origin.y / 16 + axis.y * distance };
      }
      if (!worldPoint && this.scene.skillModes?.[skillId]) {
        // A tap with no aim primes the skill for the next world click.
        this.selectedSkillId = skillId;
        return null;
      }
      let hit = null;
      if (worldPoint) {
        hit = this.#findHostileTargetAt(worldPoint, remotes, true);
        if (hit) this.choose(hit);
      }
      this.sound?.play('ui');
      const sent = this.#dispatchConfiguredSkill(skillId, { worldPoint, target: hit, ownerSample });
      if (sent && this.repeatableSkills.has(skillId)) {
        return {
          firstDelayMs: 250,
          intervalMs: 120,
          repeat: () =>
            Boolean(
              this.client.ready &&
                this.#dispatchConfiguredSkill(skillId, { worldPoint, target: hit, ownerSample: currentOwner() }),
            ),
        };
      }
      return null;
    }

    // Classic mode: toggle skill selection on Q~Y; next primary click casts!
    this.selectedSkillId = this.selectedSkillId === skillId ? null : skillId;
    this.sound?.play('ui');
    return null;
  }

  // 1~6 quick item slots (bag slots 0..5 -> APP_CMD.USE_ITEM = 6)
  triggerQuickItem(slotIndex) {
    if (!this.client.ready || slotIndex < 0 || slotIndex >= 6) return false;
    this.sound?.play('ui');
    return Boolean(this.requestApplication(6, slotIndex));
  }

  // Right-click context menu hook on another player (returns true if menu claimed right-click)
  secondaryContext(point, clientPoint, remotes = []) {
    if (!this.state || !this.client.ready || !point) return false;
    const playerHit = this.#findPlayerAt(point, remotes);
    if (!playerHit) return false;
    if (typeof this.onContextMenu === 'function') {
      const claimed = this.onContextMenu(playerHit, clientPoint, point);
      if (claimed) {
        this.contextMenuTarget = playerHit.id;
        return true;
      }
    }
    if (typeof this.extension?.onPlayerContextMenu === 'function') {
      if (this.extension.onPlayerContextMenu(playerHit, clientPoint, point)) {
        this.contextMenuTarget = playerHit.id;
        return true;
      }
    }
    return false;
  }

  choose(target) {
    if (!this.client.ready) return false;
    const vital = this.vitalById.get(target.id) ?? this.state?.vitals.find(v => v.id === target.id);
    if (!vital?.health?.current) return false;
    if (this.attack(target)) {
      this.sound?.play('ui');
      this.selected = target.id;
      this.pendingApproach = null;
      return true;
    }
    return false;
  }

  #findStallAt(point, remotes) {
    if (typeof this.extension?.pickStall === 'function') {
      const extStall = this.extension.pickStall(point, remotes);
      if (extStall) return extStall;
    }
    const extStalls = this.extension?.getStalls?.() ?? [];
    const overlayStalls = this.worldOverlay?.stalls ?? [];
    return pickWorldStall(point, [...extStalls, ...overlayStalls, ...(this.scene.stalls ?? [])]);
  }

  #findPlayerAt(point, remotes) {
    let best = null;
    let bestDist = 42 * 42;
    for (const r of remotes) {
      const actor = this.actors.get(r.id);
      if (actor?.kind !== 'player' || !actor.online) continue;
      const d = actorDistanceSquared(point,r);
      if (d < bestDist) {
        bestDist = d;
        best = { id: r.id, x: r.x, y: r.y, actor };
      }
    }
    return best;
  }

  #findNpcOrPortalAt(point, remotes) {
    const candidates = [];
    let best = Infinity;
    const direct = point.surface != null && point.kind === 'actor';
    for (const portal of direct ? [] : this.scene.portals ?? []) {
      if (portal.policyClosed) continue;
      const distance = Math.hypot(portal.x - point.x, portal.y - point.y);
      if (!Number.isFinite(distance) || distance > (portal.hitRadiusPx ?? 36) || distance > best) continue;
      if (distance < best) candidates.length = 0;
      best = distance;
      candidates.push(portal);
    }
    if (candidates.length) {
      const portal = candidates.length === 1 ? candidates[0] : this.scene.resolvePortal?.([...candidates], point);
      if (!candidates.includes(portal)) return null;
      const stop = portal.approach ?? portal.trigger ?? portal;
      const trigger = portal.trigger ?? stop;
      const radius = portal.triggerRadiusPx ?? 72;
      if (![stop.x, stop.y, trigger.x, trigger.y, radius].every(Number.isFinite) || radius < 0) return null;
      return {
        kind: 'portal', id: portal.id ?? portal.label, portal,
        unitsX: Math.round(trigger.x * 16), unitsY: Math.round(trigger.y * 16),
        stopUnits: { x: Math.round(stop.x * 16), y: Math.round(stop.y * 16) },
        radiusUnits: Math.round(radius * 16),
      };
    }
    for (const r of remotes) {
      const actor = this.actors.get(r.id);
      if (actor?.kind !== 'npc') continue;
      const vital = this.vitalById.get(r.id);
      // Service NPCs have no combat health (or explicit friendly flag)
      if (vital?.health?.current > 0 && !this.scene.friendlyNpcs?.includes(actor.species)) continue;
      if (actorDistanceSquared(point,r) <= 40 * 40) {
        return {
          kind: 'npc',
          id: r.id,
          species: actor.species,
          unitsX: Math.round(r.x * 16),
          unitsY: Math.round(r.y * 16),
          radiusUnits: 1536,
        };
      }
    }
    return null;
  }

  #findHostileTargetAt(point, remotes, allowPlayer = true) {
    if (!this.state) return null;
    const remoteById = new Map(remotes.map(r => [r.id, r]));
    let best = null;
    let bestDist = 45 * 45;
    for (const t of this.state.targets) {
      const p = remoteById.get(t.id);
      if (!p) continue;
      const actor = this.actors.get(t.id);
      if (actor?.kind === 'player' && !allowPlayer) continue;
      const vital = this.vitalById.get(t.id);
      if (!vital?.health?.current) continue;
      const d = actorDistanceSquared(point,p);
      if (d < bestDist) {
        bestDist = d;
        best = t;
      }
    }
    return best;
  }

  // 5-stage Primary Left-Click Arbitration:
  // 1. Stall -> 2. Peaceful player whisper -> 3. Approach & auto-pickup drop ->
  // 4. NPC/portal approach interaction -> 5. Hostile target lock / primed skill cast.
  pick(point, remotes, ownerSample = null, modifiers = {}) {
    if (!this.state || !this.client.ready || !point) return false;
    this.cancelPendingApproach();
    const ctrlHeld = Boolean(modifiers.ctrlHeld);
    const primedSkillId = this.selectedSkillId;

    const direct = point.surface != null && point.kind === 'actor';
    const stallHit = !direct && this.#findStallAt(point, remotes);
    const playerHit = !ctrlHeld && primedSkillId == null && !this.scene.pvpFreeForAll
      ? this.#findPlayerAt(point, remotes)
      : null;
    const dropHit = !direct && pickGroundDrop(point, this.groundDrops);
    const npcOrPortalHit = primedSkillId == null ? this.#findNpcOrPortalAt(point, remotes) : null;
    const hostileTargetHit = this.#findHostileTargetAt(
      point,
      remotes,
      ctrlHeld || Boolean(this.scene.pvpFreeForAll),
    );

    const decision = arbitratePrimaryOrder({
      stallHit,
      peacefulPlayerHit: playerHit,
      dropHit,
      npcOrPortalHit,
      primedSkillId,
      hostileTargetHit,
      directionalSlash: Boolean(this.onDirectionalSlash),
      ctrlHeld,
    });

    if (!decision) return false;

    const authPos = ownerSample?.authority ?? ownerSample?.logical ?? null;

    if (decision.stage === 'stall') {
      const sx = Math.round(stallHit.x * 16);
      const sy = Math.round(stallHit.y * 16);
      if (authPos && (sx - authPos.x) ** 2 + (sy - authPos.y) ** 2 <= 2400 * 2400) {
        this.extension?.onOpenStall?.(stallHit);
        this.onInteract?.({ kind: 'stall', target: stallHit });
        return { kind: 'stall', combat: false };
      }
      if (!this.#beginApproach({ kind: 'stall', x: sx, y: sy, radiusUnits: 2400, target: stallHit, hitPoint: {...point} }, ownerSample)) return false;
      return { kind: 'stall', combat: false };
    }

    if (decision.stage === 'whisper') {
      this.whisperTarget = playerHit.id;
      this.sound?.play('ui');
      this.onWhisperTarget?.(playerHit.id, playerHit.actor);
      return { kind: 'whisper', targetId: playerHit.id, combat: false };
    }

    if (decision.stage === 'pickup') {
      // Authoritative-range check (88px = 1408 units inside server's 96px = 1536 check)
      // avoids premature REJECTED when local prediction is ahead of authority!
      if (authPos && dropHit.dropId > 0) {
        const dx = dropHit.logicalUnitsX - authPos.x;
        const dy = dropHit.logicalUnitsY - authPos.y;
        if (dx * dx + dy * dy <= 1408 * 1408) {
          this.pendingApproach = null;
          if (this.extension?.onPickDrop) {
            const ok = this.extension.onPickDrop(dropHit, {
              ...ownerSample,
              logical: authPos,
            });
            return ok ? { kind: 'pickup', dropId: dropHit.dropId, combat: false } : false;
          }
          this.sound?.play('pickup');
          return this.requestApplication(7, dropHit.dropId)
            ? { kind: 'pickup', dropId: dropHit.dropId, combat: false }
            : false;
        }
      }
      if (!this.#beginApproach({
        kind: 'pickup',
        dropId: dropHit.dropId,
        x: dropHit.logicalUnitsX,
        y: dropHit.logicalUnitsY,
        radiusUnits: 1408,
      }, ownerSample)) return false;
      return { kind: 'pickup', dropId: dropHit.dropId, combat: false };
    }

    if (decision.stage === 'interact') {
      const t = npcOrPortalHit;
      if (authPos && (t.unitsX - authPos.x) ** 2 + (t.unitsY - authPos.y) ** 2 <= t.radiusUnits ** 2) {
        this.pendingApproach = null;
        this.onInteract?.(t);
        return { kind: t.kind, combat: false };
      }
      if (!this.#beginApproach({
        kind: 'interact',
        x: t.unitsX,
        y: t.unitsY,
        radiusUnits: t.radiusUnits,
        target: t,
      }, ownerSample)) return false;
      return { kind: t.kind, combat: false };
    }

    if (decision.stage === 'skill') {
      this.selectedSkillId = null;
      if (hostileTargetHit) this.choose(hostileTargetHit);
      this.sound?.play('ui');
      this.#dispatchConfiguredSkill(primedSkillId, {
        worldPoint: point,
        target: hostileTargetHit,
        ownerSample,
      });
      return {
        kind: 'skill',
        skillId: primedSkillId,
        target: hostileTargetHit,
        combat: true,
        repeatable: this.repeatableSkills.has(primedSkillId),
      };
    }

    if (decision.stage === 'attack') {
      if (this.choose(hostileTargetHit)) {
        return { kind: 'attack', target: hostileTargetHit, combat: true };
      }
      return false;
    }

    if (decision.stage === 'slash') {
      this.onDirectionalSlash?.(point, ownerSample);
      return { kind: 'slash', combat: true };
    }

    return false;
  }

  #pushWorldFloatingFeedback(entityId, anchorX, anchorY, now) {
    const labels = this.worldOverlay.labels;
    const notice = this.presentation.controlNotice(entityId, now);
    if (notice) {
      labels.push({
        kind: 'control',
        entityId,
        text: (['减速', '冻结', '眩晕', '麻痹', '石化'][notice.kind] ?? '控制') + (notice.ended ? '已结束' : '生效'),
        x: anchorX,
        y: anchorY - 12,
        r: 1.0,
        g: 0.9,
        b: 0.62,
        alpha: 1,
        scale: 1,
      });
    }
    const owner = this.state.owner.id;
    const h = this.presentation.healing(entityId, now, true);
    if (h) {
      labels.push({
        kind: 'healing',
        entityId, sourceId: h.sourceId,
        text: h.amount ? `+${h.amount}` : '治疗生效',
        x: anchorX,
        y: anchorY - 18 - 22 * h.progress,
        r: 0.5,
        g: 1.0,
        b: 0.75,
        alpha: Math.max(0, 1 - h.progress),
        scale: entityId === owner || h.sourceId === owner ? 1.4 : 1.15,
      });
    }
    const loss = this.presentation.netLoss(entityId, now);
    if (loss) {
      labels.push({
        kind:'damage', entityId, text:`净−${loss}`, x:anchorX, y:anchorY-44,
        r:0.95, g:0.75, b:0.55, alpha:0.9, scale:1,
      });
    }
    const hit = this.presentation.damage(entityId, now, true);
    if (hit) {
      labels.push({
        kind: 'damage',
        entityId, sourceId: hit.sourceId,
        text: hit.amount === 0 ? '护盾吸收' : `−${hit.amount}`,
        x: anchorX,
        y: anchorY - 12 - 24 * hit.progress,
        r: 1.0,
        g: entityId === owner ? 0.44 : 0.83,
        b: 0.42,
        alpha: Math.max(0, 1 - hit.progress),
        scale: entityId === owner || hit.sourceId === owner ? 1.55 : 1.25,
      });
    }
  }

  get visibleProjectileCount() {
    return this.worldOverlay.flights.length;
  }

  // Zero-DOM world-space overlay assembly: all world HP/shield bars, 3-color shield halos,
  // target selection rings, projectiles, drop nameplates, actor names & floating damage/heal
  // emit pure logical-coordinate descriptors consumed by `SpriteView.draw()` in batched WebGL2!
  render(view, remotes, sample, now) {
    if (!this.state) return;
    this.tickApproach(sample, remotes);
    this.renderComponents(now);

    const ownerId = this.state.owner.id;
    const ownerVital = this.vitalById.get(ownerId);
    const hpText = ownerVital?.health
      ? `生命 ${ownerVital.health.current}/${ownerVital.health.maximum} · `
      : '';
    const whisperText = this.whisperTarget ? ` · 私聊目标 ${this.whisperTarget}` : '';
    const stateText = `${hpText}${phases[this.state.phase] ?? '等待状态'} · 已观察 ${this.hits} 次命中${whisperText}`;
    const stateEl = this.panel.querySelector('.battle-state');
    if (stateEl.textContent !== stateText) stateEl.textContent = stateText;

    const pose = this.presentation.pose(ownerId, now);
    const batch = this.presentation.lastBatch;
    // Keep the progress indicator off the layout path before the canvas
    // reads its dimensions. Only the visual fill changes.
    const fill=pose?.windup ? pose.progress / 0.72 : 0;
    if (fill!==this.progressFill) {
      this.panel.querySelector('.battle-progress i').style.transform='scaleX('+fill+')';
      this.progressFill=fill;
    }
    const batchText =
      now - this.presentation.cancelledAt < 1200
        ? '前摇已取消'
        : batch
          ? `上次攻击：${batch.count} 个目标，共 ${batch.damage} 点伤害`
          : '等待第一次命中';
    const batchEl = this.panel.querySelector('.battle-batch');
    if (batchEl.textContent !== batchText) batchEl.textContent = batchText;

    const ov = this.worldOverlay;
    ov.selectedTargetId = this.state.target?.id ?? this.selected ?? null;
    ov.shields.clear();
    ov.flights.length = 0;
    ov.bars.length = 0;
    ov.labels.length = 0;
    ov.vfx.length = 0;
    ov.stalls.length = 0;
    ov.expressions.length = 0;

    if (this.pendingHitFlashIds.length && typeof view?.triggerHitFlash === 'function') {
      for (const f of this.pendingHitFlashIds) {
        view.triggerHitFlash(f.id, f.at);
      }
      this.pendingHitFlashIds.length = 0;
    }

    const remoteById = new Map();
    for (const r of remotes) remoteById.set(r.id, r);
    this.renderOrdnance(view, remoteById, sample, now);

    // 1. Ground drop nameplates + Stall signboard nameplates (zero DOM!)
    for (const stall of [...(this.extension?.getStalls?.() ?? []), ...(this.scene.stalls ?? [])]) {
      if (!Number.isFinite(stall?.x) || !Number.isFinite(stall?.y)) continue;
      if (stall.title) {
        ov.labels.push({
          kind: 'stall-sign',
          stallId: stall.id ?? stall.ownerPlayerId,
          text: stall.title,
          x: stall.x,
          y: stall.y + (stall.signOffsetY ?? -52),
          r: 1.0,
          g: 0.94,
          b: 0.72,
          alpha: 1,
          scale: 0.95,
          pill: true,
        });
      }
    }
    for (const drop of this.groundDrops) {
      ov.labels.push({
        kind: 'drop',
        dropKey: drop.key,
        text: this.formatDropLabel(drop),
        x: drop.x,
        y: drop.y - 18,
        r: 1.0,
        g: 0.9,
        b: 0.58,
        alpha: 1,
        scale: 0.95,
        pill: true,
      });
    }

    // 2. Owner overhead HP bar & floating damage/heal/control feedback (zero DOM!)
    if (sample?.presentation) {
      const ox = sample.presentation.x / 16;
      const oy = sample.presentation.y / 16 - 48;
      const hasHit = Boolean(this.presentation.damage(ownerId, now));
      const hasHeal = Boolean(this.presentation.healing(ownerId, now));
      const hasCtrl = Boolean(this.presentation.controlNotice(ownerId, now));
      const damaged = ownerVital?.health && ownerVital.health.current < ownerVital.health.maximum;
      if (hasHit || hasHeal || hasCtrl || damaged) {
        if (ownerVital?.health) {
          ov.bars.push({
            entityId: ownerId,
            x: ox,
            y: oy + 6,
            widthPx: 46,
            heightPx: 5,
            ratio: ownerVital.health.current / Math.max(1, ownerVital.health.maximum),
            shieldRatio: ov.shields.has(ownerId) ? 1 : 0,
            r: 0.36,
            g: 0.84,
            b: 0.5,
          });
          ov.labels.push({
            kind: 'owner-vital',
            entityId: ownerId,
            text: `${ownerVital.health.current}/${ownerVital.health.maximum}`,
            x: ox,
            y: oy - 2,
            r: 0.92,
            g: 1.0,
            b: 0.88,
            alpha: 1,
            scale: 0.95,
          });
        }
        this.#pushWorldFloatingFeedback(ownerId, ox, oy, now);
      }
    }

    // 3. Remote target overhead names, HP/shield bars, status timers & floating feedback (zero DOM!)
    const ms = this.serverNow(now);
    const {byEntity} = this.#componentIndex();
    for (const target of this.state.targets) {
      const actor = remoteById.get(target.id);
      const vital = this.vitalById.get(target.id);
      if (!actor || !vital?.health) continue;
      const ax = actor.x;
      const ay = actor.y - 46;
      const isSelected = ov.selectedTargetId === target.id;
      ov.bars.push({
        entityId: target.id,
        x: ax,
        y: ay + 6,
        widthPx: 44,
        heightPx: 4,
        ratio: vital.health.current / Math.max(1, vital.health.maximum),
        shieldRatio: ov.shields.has(target.id) ? 1 : 0,
        r: isSelected ? 0.98 : 0.43,
        g: isSelected ? 0.88 : 0.75,
        b: isSelected ? 0.38 : 0.43,
      });

      let text = vital.health.current
        ? `${this.buttons.get(target.id)?.textContent ?? '目标'} ${vital.health.current}/${vital.health.maximum}`
        : (this.scene.lifecycle ? '已倒下 · 等待尸体回收' : '已倒下 · 等待恢复');

      const effects=byEntity.get(target.id);
      if (effects) {
        // Only reuse passive countdown text from the same replica. HP,
        // target changes, positions and combat feedback are always live.
        const cached=view?.cpuLimited && !isSelected && ms>=effects.at && ms-effects.at<100 &&
          effects.showStatuses===this.scene.statuses && effects.showControls===this.scene.controls;
        if (!cached) {
          effects.at=ms;
          effects.showStatuses=this.scene.statuses;
          effects.showControls=this.scene.controls;
          effects.suffix=this.#statusText(effects,ms);
        }
        text+=effects.suffix;
      }

      ov.labels.push({
        kind: 'actor',
        entityId: target.id,
        text,
        x: ax,
        y: ay - 2,
        r: isSelected ? 1.0 : 1.0,
        g: isSelected ? 0.94 : 0.96,
        b: isSelected ? 0.47 : 0.79,
        alpha: 1,
        scale: 0.95,
      });
      this.#pushWorldFloatingFeedback(target.id, ax, ay, now);
    }

    this.extension?.render?.(view, remotes, sample, now, this);
  }

  #statusText(effects,ms) {
    let text='';
    if (this.scene.statuses) {
      const states = effects.statuses;
      if (states.length) {
        text +=
          '\n' +
          states
            .map(
              r =>
                (r.words[0] === 11 ? '灼烧' : r.words[0] === 12 ? '中毒' : '持续伤害') +
                ' ' +
                Math.max(0, (r.words[4] + r.words[5] * 4294967296 - ms) / 1000).toFixed(1) +
                's',
            )
            .join(' / ');
      }
    }
    if (this.scene.controls) {
      const states = effects.controls;
      if (states.length) {
        text +=
          '\n' +
          states
            .map(
              r =>
                (['减速', '冻结', '眩晕', '麻痹', '石化'][r.words[6] - 5] ?? '控制') +
                ' ' +
                Math.max(0, (r.words[4] + r.words[5] * 4294967296 - ms) / 1000).toFixed(1) +
                's',
            )
            .join(' / ');
      }
    }
    return text;
  }

  renderOrdnance(_view, remoteByIdOrArray, sample, now) {
    const getRemote =
      remoteByIdOrArray instanceof Map
        ? id => remoteByIdOrArray.get(id)
        : id => remoteByIdOrArray.find(a => a.id === id);
    const serverNow = this.serverNow(now);
    const ov = this.worldOverlay;
    for (const r of this.#componentIndex().ordnance) {
      const w = r.words;
      if (r.kind === 8) {
        const start = w[7] + w[8] * 4294967296;
        const end = w[9] + w[10] * 4294967296;
        if (serverNow < start || serverNow > end + (w[14] === 1 ? 300 : 0)) continue;
        const f = Math.max(0, Math.min(1, (serverNow - start) / Math.max(1, end - start)));
        const x = ((w[3] | 0) + ((w[5] | 0) - (w[3] | 0)) * f) / 16;
        const y = ((w[4] | 0) + ((w[6] | 0) - (w[4] | 0)) * f) / 16;
        ov.flights.push({
          entity: r.entity,
          x,
          y,
          blast: w[14] === 1,
          radius: w[14] === 1 ? Math.max(8, w[13] / 16) : 8,
          variant: w[12] >>> 0,
        });
      } else if (r.kind === 7) {
        const pos =
          r.entity === this.state.owner.id
            ? sample?.presentation
              ? { x: sample.presentation.x / 16, y: sample.presentation.y / 16 }
              : null
            : getRemote(r.entity);
        if (!pos) continue;
        // 0 = absorb (cyan), 1 = mana (violet-blue), 2 = reflect/gold
        const shieldKind = w[1] === 0 ? 0 : w[1] === 1 ? 1 : 2;
        ov.shields.set(r.entity, shieldKind);
        ov.labels.push({
          kind: 'shield',
          entityId: r.entity,
          text: w[1] === 0 ? `护盾 ${w[2]}` : '法力盾',
          x: pos.x + 28,
          y: pos.y - 36,
          r: 0.55,
          g: 0.91,
          b: 1.0,
          alpha: 0.95,
          scale: 0.9,
        });
      }
    }
  }

  renderComponents(now) {
    const panel = this.panel.querySelector('.ability-panel');
    if (!panel) return;
    const id = this.state.owner.id;
    const {resource, shield, byEntity, skills, buffs} = this.#componentIndex();
    const serverNow = this.serverNow(now);
    const hp = this.vitalById.get(id)?.health;
    let resText = resource ? '精力 ' + resource.words[1] + ' / ' + resource.words[2] : '精力同步中…';
    if (hp) {
      resText += ' · 生命 ' + hp.current + ' / ' + hp.maximum + (this.scene.monsters ? '（训练恢复）' : '');
    }
    if (this.scene.controls) {
      const controls = byEntity.get(id)?.controls;
      if (controls?.length) {
        resText +=
          ' · ' +
          controls
            .map(
              r =>
                (['减速', '冻结', '眩晕', '麻痹', '石化'][r.words[6] - 5] ?? '控制') +
                ' ' +
                Math.max(0, (r.words[4] + r.words[5] * 4294967296 - serverNow) / 1000).toFixed(1) +
                's',
            )
            .join(' / ') +
          (controls.some(r => r.words[6] > 5) ? ' · 暂不能移动或攻击' : '');
      }
    }
    if (shield) {
      const w = shield.words;
      const left = Math.max(0, (w[5] + w[6] * 4294967296 - serverNow) / 1000);
      resText += ' · ' + (w[1] === 0 ? '护盾 ' + w[2] : '法力盾') + (w[7] ? ' / ' + left.toFixed(1) + 's' : '');
    }
    const healing = this.presentation.healing(id, now);
    if (healing) {
      resText += ' · ' + (healing.amount ? '治疗 +' + healing.amount : '治疗生效');
    }
    const resEl = panel.querySelector('.resource-state');
    if (resEl.textContent !== resText) resEl.textContent = resText;

    for (const button of panel.querySelectorAll('[data-skill]')) {
      const skillNum = Number(button.dataset.skill);
      const s = skills.get(skillNum);
      const disabled = !this.client.ready || !s;
      if (button.disabled !== disabled) button.disabled = disabled;
      button.classList.toggle('primed', this.selectedSkillId === skillNum);
      if (button.dataset.treatment && button.hidden !== !s) button.hidden = !s;
      if (s) {
        const w = s.words;
        const left = Math.max(0, (w[7] + w[8] * 4294967296 - serverNow) / 1000);
        const nextLabel = (w[3] ? '✓ ' : '') + button.dataset.label + (left > 0 ? ' (' + left.toFixed(1) + 's)' : '');
        if (button.textContent !== nextLabel) button.textContent = nextLabel;
      }
    }

    const buffText = buffs.length
      ? buffs
          .map(r => {
            const left = Math.max(0, (r.words[4] + r.words[5] * 4294967296 - serverNow) / 1000);
            return (r.entity === id ? '自身' : '附近角色') + '增益 ' + (left > 0 ? left.toFixed(1) + 's' : '等待到期确认');
          })
          .join(' · ')
      : '当前无增益';
    const buffEl = panel.querySelector('.buff-state');
    if (buffEl.textContent !== buffText) buffEl.textContent = buffText;

    const buttons = panel.querySelector('.buff-buttons');
    const live = new Set();
    for (const r of buffs.filter(r => r.entity === id && r.words[2] + ':' + r.words[3] === id)) {
      const key = r.instance + ':' + r.words[1];
      live.add(key);
      let button = [...buttons.children].find(b => b.dataset.key === key);
      if (!button) {
        button = document.createElement('button');
        button.dataset.key = key;
        button.textContent = '取消自身增益';
        button.onclick = () => {
          this.sound?.play('ui');
          this.control(8, r.instance, r.words[1]);
        };
        buttons.append(button);
      }
      if (button.disabled !== !this.client.ready) button.disabled = !this.client.ready;
    }
    for (const b of [...buttons.children]) {
      if (!live.has(b.dataset.key)) b.remove();
    }
  }

  snapshot() {
    return {
      components: this.componentData,
      groundDrops: this.groundDrops.map(d => ({
        ...d,
        exclusiveOwner: d.exclusiveOwner?.toString() ?? null,
        members: d.members.map(String),
      })),
      state: this.state
        ? {
            ...this.state,
            received: String(this.state.received),
            retired: String(this.state.retired),
          }
        : null,
      events: this.events,
      hits: this.hits,
      selected: this.selected,
      selectedSkillId: this.selectedSkillId,
      whisperTarget: this.whisperTarget,
      pendingApproach: this.pendingApproach,
      battleStateCalls: this.battleStateCalls,
      worldOverlay: {
        selectedTargetId: this.worldOverlay.selectedTargetId,
        shields: [...this.worldOverlay.shields.entries()],
        flights: this.worldOverlay.flights.length,
        bars: this.worldOverlay.bars.length,
        labels: this.worldOverlay.labels.length,
        domWorldNodes: this.overlay?.children?.length ?? 0,
      },
      privateDeltas: this.privateDeltas.length,
      lastBatch: this.presentation.lastBatch,
      poses: [...this.presentation.actors.keys()].map(id => ({
        id,
        pose: this.presentation.pose(id, performance.now()),
      })),
      extension: this.extension?.snapshot?.() ?? null,
    };
  }
}
