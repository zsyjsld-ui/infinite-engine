// Unified retro 2.5D desktop mouse/keyboard + mobile touch controller:
// - Desktop default: Right-click context menu / pure movement (single-click sends 1 RouteGoal,
//   hold-drag streams Goal + promotes on release); Left-click 5-stage priority arbitration
//   with WorldPrimaryHold repeat; Q/W/E/R/T/Y 6-slot skill bar + SmartCastCursor, 1~6 quick
//   items, Shift walk/run toggle, Ctrl force-attack modifier, IME (isComposing / 229) &
//   input focus guards, and optional WASD 8-way switch (default OFF so W stays skill slot 2).
// - Mobile touch: iPadOS pointerId < -1 guard, 10px touch deadzone (monster-pack drag escape),
//   500ms stationary long-press menu, 2-finger pinch-zoom, floating-base VirtualJoystick,
//   and MobileSkillPad drag-aim with -125px swipe-up / 190px pull-out cancel.

export function classifyViewport(width, height) {
  const w = Math.max(1, Number(width) || 800);
  const h = Math.max(1, Number(height) || 600);
  const compact = w <= 768 || h <= 540;
  return {
    width: w,
    height: h,
    compact,
    orientation: w >= h ? 'landscape' : 'portrait',
    hudCollapsedDefault: compact && h < w,
  };
}

export function isInvalidPointerId(pointerId) {
  return typeof pointerId === 'number' && (!Number.isFinite(pointerId) || pointerId < -1);
}

export function isEditingElement(el) {
  if (!el || typeof el !== 'object') return false;
  if (el.isContentEditable) return true;
  const tag = typeof el.tagName === 'string' ? el.tagName.toUpperCase() : '';
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
}

export class SmartCastCursor {
  constructor() {
    this.point = null;
  }
  remember(clientPoint) {
    if (
      clientPoint &&
      Number.isFinite(clientPoint.x) &&
      Number.isFinite(clientPoint.y)
    ) {
      this.point = { x: clientPoint.x, y: clientPoint.y };
    }
  }
  clear() {
    this.point = null;
  }
  project(worldProjector) {
    if (!this.point || typeof worldProjector !== 'function') return null;
    const world = worldProjector({ ...this.point });
    return world && Number.isFinite(world.x) && Number.isFinite(world.y)
      ? (world.surface != null ? { ...world } : { x: world.x, y: world.y })
      : null;
  }
}

export class WorldPrimaryHold {
  constructor() {
    this.held = null;
  }
  clear() {
    this.held = null;
  }
  begin(scope, combat, target = null, repeatableSkill = false) {
    this.held = {
      scope: { ...scope },
      combat: Boolean(combat),
      target: target ? { ...target } : null,
      repeatableSkill: Boolean(repeatableSkill),
    };
  }
  repeatPlan(
    scope,
    active,
    attackSpeed = 1,
    canRepeatSkill = false,
    findTarget = null,
  ) {
    const held = this.held;
    if (!held || !active || !held.combat) {
      this.clear();
      return null;
    }
    for (const k of Object.keys(held.scope)) {
      if (scope[k] !== held.scope[k]) {
        this.clear();
        return null;
      }
    }
    if (held.target && typeof findTarget === 'function') {
      const current = findTarget(held.target.id);
      if (!current || (held.target.generation !== undefined && current.generation !== held.target.generation)) {
        this.clear();
        return null;
      }
    }
    if (scope.selectedSkill != null && (!held.repeatableSkill || !canRepeatSkill)) {
      this.clear();
      return null;
    }
    const speed = Number.isFinite(attackSpeed) && attackSpeed > 0 ? Math.max(0.3, attackSpeed) : 1;
    return {
      firstDelayMs: Math.max(60, Math.round(500 / speed)),
      intervalMs: 60,
    };
  }
}

const SKILL_HOTKEYS = ['KeyQ', 'KeyW', 'KeyE', 'KeyR', 'KeyT', 'KeyY'];
const WASD_KEYS = new Set(['KeyW', 'KeyA', 'KeyS', 'KeyD']);

export class ClassicKeyboardController {
  constructor({
    wasdEnabled = false,
    smartCastEnabled = false,
    onDirection = null,
    onStop = null,
    onSkillSlot = null,
    onQuickItem = null,
    onToggleMoveMode = null,
    onPanelShortcut = null,
  } = {}) {
    this.wasdEnabled = Boolean(wasdEnabled);
    this.smartCastEnabled = Boolean(smartCastEnabled);
    this.runMode = true;
    this.composing = false;
    this.pressedKeys = new Set();
    this.suppressedKeys = new Set();
    this.heldMoveKeys = new Set();
    this.directionNeedsResend = false;
    this.skillHold = null;
    this.skillEpoch = 0;

    this.onDirection = onDirection;
    this.onStop = onStop;
    this.onSkillSlot = onSkillSlot;
    this.onQuickItem = onQuickItem;
    this.onToggleMoveMode = onToggleMoveMode;
    this.onPanelShortcut = onPanelShortcut;
  }

  get ctrlHeld() {
    if (this.composing) return false;
    return this.pressedKeys.has('ControlLeft') || this.pressedKeys.has('ControlRight');
  }

  get shiftHeld() {
    return this.pressedKeys.has('ShiftLeft') || this.pressedKeys.has('ShiftRight');
  }

  setWasdEnabled(enabled) {
    const next = Boolean(enabled);
    if (this.wasdEnabled === next) return;
    const hadMove = this.heldMoveKeys.size > 0;
    this.wasdEnabled = next;
    this.heldMoveKeys.clear();
    this.directionNeedsResend = false;
    if (!next && hadMove) this.onStop?.();
  }

  setSmartCastEnabled(enabled) {
    this.smartCastEnabled = Boolean(enabled);
  }

  compositionStart() {
    this.composing = true;
    this.cancelSkillHold();
  }

  compositionEnd() {
    this.composing = false;
  }

  cancelSkillHold() {
    this.skillEpoch++;
    this.skillHold = null;
  }

  blur() {
    const hadMove = this.heldMoveKeys.size > 0;
    this.pressedKeys.clear();
    this.suppressedKeys.clear();
    this.heldMoveKeys.clear();
    this.directionNeedsResend = false;
    this.cancelSkillHold();
    if (hadMove) this.onStop?.();
  }

  // Preserve physical held WASD keys across server relocation / stun rejection so
  // movement automatically resumes once the interruption clears.
  noteInterrupted() {
    this.cancelSkillHold();
    if (this.wasdEnabled && this.heldMoveKeys.size > 0) {
      this.directionNeedsResend = true;
    }
  }

  #computeMoveVector() {
    const x = (this.heldMoveKeys.has('KeyD') ? 1 : 0) - (this.heldMoveKeys.has('KeyA') ? 1 : 0);
    const y = (this.heldMoveKeys.has('KeyS') ? 1 : 0) - (this.heldMoveKeys.has('KeyW') ? 1 : 0);
    if (!x && !y) return { x: 0, y: 0, moving: false };
    const scale = x && y ? 23169 : 32767;
    return { x: x * scale, y: y * scale, moving: true };
  }

  emitDirection() {
    if (!this.wasdEnabled) return false;
    const vec = this.#computeMoveVector();
    if (!vec.moving) {
      this.directionNeedsResend = false;
      this.onStop?.();
      return false;
    }
    const ok = this.onDirection?.(vec.x, vec.y) !== false;
    this.directionNeedsResend = !ok;
    return ok;
  }

  syncHeldDirection(sample = null) {
    if (!this.wasdEnabled || this.heldMoveKeys.size === 0 || this.composing) return false;
    const vec = this.#computeMoveVector();
    if (!vec.moving) return false;
    const stalled =
      sample != null &&
      sample.pending === 0 &&
      !sample.motion?.moving &&
      [0, 3, 6, 7].includes(sample.phase);
    if (this.directionNeedsResend || stalled) {
      return this.emitDirection();
    }
    return false;
  }

  isBlockedByInput(event, activeElement = null) {
    return (
      this.composing ||
      Boolean(event?.isComposing) ||
      event?.keyCode === 229 ||
      isEditingElement(event?.target) ||
      isEditingElement(activeElement)
    );
  }

  keyDown(event, activeElement = null, nowMs = performance.now()) {
    const code = event?.code ?? '';
    if (!code) return false;
    const isCtrl = code === 'ControlLeft' || code === 'ControlRight';
    if (this.isBlockedByInput(event, activeElement)) {
      this.pressedKeys.delete('ControlLeft');
      this.pressedKeys.delete('ControlRight');
      this.suppressedKeys.add(code);
      this.cancelSkillHold();
      return false;
    }
    if (event.defaultPrevented) return false;
    if (!isCtrl && (event.altKey || event.metaKey || event.ctrlKey)) {
      this.suppressedKeys.add(code);
      return false;
    }
    if (this.suppressedKeys.has(code)) return false;

    if (isCtrl) {
      if (!event.repeat) this.pressedKeys.add(code);
      return true;
    }

    if (code === 'Space') {
      event.preventDefault?.();
      if (!event.repeat) {
        this.heldMoveKeys.clear();
        this.directionNeedsResend = false;
        this.cancelSkillHold();
        this.onStop?.();
      }
      return true;
    }

    // Optional WASD movement (default OFF so KeyW remains Skill Slot #2).
    if (this.wasdEnabled && WASD_KEYS.has(code)) {
      event.preventDefault?.();
      if (event.repeat) return true;
      this.pressedKeys.add(code);
      this.heldMoveKeys.add(code);
      this.emitDirection();
      return true;
    }

    if (event.repeat || this.pressedKeys.has(code)) {
      if (event.repeat) this.suppressedKeys.add(code);
      return false;
    }

    const skillSlot = SKILL_HOTKEYS.indexOf(code);
    if (skillSlot >= 0) {
      event.preventDefault?.();
      this.pressedKeys.add(code);
      this.cancelSkillHold();
      const epoch = this.skillEpoch;
      const plan = this.onSkillSlot?.(skillSlot, {
        smartCast: this.smartCastEnabled,
        ctrlHeld: this.ctrlHeld,
      });
      if (
        plan &&
        typeof plan === 'object' &&
        Number.isFinite(plan.firstDelayMs) &&
        plan.firstDelayMs > 0 &&
        Number.isFinite(plan.intervalMs) &&
        plan.intervalMs > 0 &&
        typeof plan.repeat === 'function' &&
        epoch === this.skillEpoch
      ) {
        this.skillHold = {
          code,
          epoch,
          nextAt: nowMs + plan.firstDelayMs,
          intervalMs: plan.intervalMs,
          repeat: plan.repeat,
        };
      }
      return true;
    }

    const itemMatch = /^(?:Digit|Numpad)([1-6])$/.exec(code);
    if (itemMatch) {
      event.preventDefault?.();
      this.pressedKeys.add(code);
      this.onQuickItem?.(Number(itemMatch[1]) - 1);
      return true;
    }

    if (code === 'ShiftLeft' || code === 'ShiftRight') {
      const alreadyShift = this.shiftHeld;
      this.pressedKeys.add(code);
      if (!alreadyShift) {
        this.runMode = !this.runMode;
        this.onToggleMoveMode?.(this.runMode);
      }
      return true;
    }

    if (code === 'KeyI' || code === 'KeyB') {
      event.preventDefault?.();
      this.pressedKeys.add(code);
      this.onPanelShortcut?.('inventory');
      return true;
    }
    if (code === 'KeyC') {
      event.preventDefault?.();
      this.pressedKeys.add(code);
      this.onPanelShortcut?.('attributes');
      return true;
    }
    if (code === 'KeyM') {
      event.preventDefault?.();
      this.pressedKeys.add(code);
      this.onPanelShortcut?.('map');
      return true;
    }
    if (code === 'Enter' || code === 'NumpadEnter' || code === 'Slash') {
      this.pressedKeys.add(code);
      this.onPanelShortcut?.('chat', { slash: code === 'Slash' });
      return true;
    }

    return false;
  }

  keyUp(event) {
    const code = event?.code ?? '';
    if (!code) return false;
    this.suppressedKeys.delete(code);
    const wasPressed = this.pressedKeys.delete(code);
    if (this.skillHold?.code === code) {
      this.cancelSkillHold();
    }
    if (this.heldMoveKeys.delete(code)) {
      event.preventDefault?.();
      if (this.wasdEnabled) this.emitDirection();
      return true;
    }
    return wasPressed;
  }

  tick(nowMs = performance.now(), activeElement = null) {
    const hold = this.skillHold;
    if (!hold) return;
    if (
      this.composing ||
      isEditingElement(activeElement) ||
      !this.pressedKeys.has(hold.code) ||
      hold.epoch !== this.skillEpoch
    ) {
      this.cancelSkillHold();
      return;
    }
    if (nowMs < hold.nextAt) return;
    hold.nextAt = nowMs + hold.intervalMs;
    if (!hold.repeat()) {
      this.cancelSkillHold();
    }
  }
}

export class VirtualJoystick {
  constructor({ radius = 44, deadzone = 4, onMove = null } = {}) {
    this.radius = Math.max(12, radius);
    this.deadzone = Math.max(1, deadzone);
    this.onMove = onMove;
    this.pointerId = null;
    this.home = { x: 0, y: 0 };
    this.center = { x: 0, y: 0 };
    this.stick = { x: 0, y: 0 };
    this.baseOffset = { x: 0, y: 0 };
    this.knobOffset = { x: 0, y: 0 };
  }

  get active() {
    return this.pointerId !== null;
  }

  pointerDown(event) {
    if (isInvalidPointerId(event?.pointerId)) return false;
    if (this.pointerId !== null) return false;
    const id = event?.pointerId ?? 1;
    const x = Number(event.clientX) || 0;
    const y = Number(event.clientY) || 0;
    this.pointerId = id;
    this.home = { x, y };
    this.center = { x, y };
    this.stick = { x: 0, y: 0 };
    this.baseOffset = { x: 0, y: 0 };
    this.knobOffset = { x: 0, y: 0 };
    return true;
  }

  pointerMove(event) {
    if (isInvalidPointerId(event?.pointerId)) return false;
    const id = event?.pointerId ?? 1;
    if (this.pointerId !== id) return false;
    const x = Number(event.clientX) || 0;
    const y = Number(event.clientY) || 0;
    let dx = x - this.center.x;
    let dy = y - this.center.y;
    const dist = Math.hypot(dx, dy);
    // Floating base: pulling past radius drags the base center along with the thumb.
    if (dist > this.radius) {
      this.center.x = x - (dx / dist) * this.radius;
      this.center.y = y - (dy / dist) * this.radius;
      dx = x - this.center.x;
      dy = y - this.center.y;
    }
    const knobLen = Math.hypot(dx, dy);
    this.baseOffset = { x: this.center.x - this.home.x, y: this.center.y - this.home.y };
    this.knobOffset = { x: dx, y: dy };
    if (knobLen > this.deadzone) {
      this.stick = { x: dx / knobLen, y: dy / knobLen };
      const scale = 32767;
      const vx = Math.max(-32767, Math.min(32767, Math.round(this.stick.x * scale)));
      const vy = Math.max(-32767, Math.min(32767, Math.round(this.stick.y * scale)));
      const magSq = vx * vx + vy * vy;
      if (magSq > 32767 * 32767) {
        const inv = 32767 / Math.sqrt(magSq);
        this.onMove?.(Math.trunc(vx * inv), Math.trunc(vy * inv), true);
      } else {
        this.onMove?.(vx, vy, true);
      }
    } else {
      this.stick = { x: 0, y: 0 };
      this.onMove?.(0, 0, false);
    }
    return true;
  }

  pointerUp(event) {
    if (isInvalidPointerId(event?.pointerId)) return false;
    const id = event?.pointerId ?? 1;
    if (this.pointerId !== id) return false;
    return this.#end();
  }

  pointerCancel(event) {
    if (event?.pointerId !== undefined && isInvalidPointerId(event.pointerId)) return false;
    if (event?.pointerId !== undefined && this.pointerId !== event.pointerId) return false;
    if (this.pointerId === null) return false;
    return this.#end();
  }

  #end() {
    this.pointerId = null;
    this.stick = { x: 0, y: 0 };
    this.baseOffset = { x: 0, y: 0 };
    this.knobOffset = { x: 0, y: 0 };
    this.onMove?.(0, 0, false);
    return true;
  }
}

export class MobileSkillPad {
  constructor({
    aimDeadzonePx = 12,
    maxAimRadiusPx = 80,
    cancelUpPx = -125,
    cancelRadiusPx = 190,
    isChargeSlot = () => false,
    onAimChange = null,
    onCast = null,
    onChargePhase = null,
  } = {}) {
    this.aimDeadzonePx = aimDeadzonePx;
    this.maxAimRadiusPx = maxAimRadiusPx;
    this.cancelUpPx = cancelUpPx;
    this.cancelRadiusPx = cancelRadiusPx;
    this.isChargeSlot = isChargeSlot;
    this.onAimChange = onAimChange;
    this.onCast = onCast;
    this.onChargePhase = onChargePhase;
    this.active = null;
  }

  get activeSlot() {
    return this.active?.slot ?? null;
  }

  get canceled() {
    return Boolean(this.active?.canceled);
  }

  pointerDown(slot, event, nowMs = performance.now()) {
    if (isInvalidPointerId(event?.pointerId) || this.active) return false;
    const id = event?.pointerId ?? 1;
    const charge = Boolean(this.isChargeSlot(slot));
    this.active = {
      pointerId: id,
      slot,
      startX: Number(event.clientX) || 0,
      startY: Number(event.clientY) || 0,
      startedAt: nowMs,
      charge,
      phaseDone: false,
      canceled: false,
      draggedAim: false,
      angle: 0,
      dragRatio: 0,
    };
    if (charge) {
      this.onChargePhase?.(slot, 'start', 0, 0);
    }
    return true;
  }

  pointerMove(event, nowMs = performance.now()) {
    if (isInvalidPointerId(event?.pointerId) || !this.active) return false;
    const id = event?.pointerId ?? 1;
    if (this.active.pointerId !== id) return false;
    const dx = (Number(event.clientX) || 0) - this.active.startX;
    const dy = (Number(event.clientY) || 0) - this.active.startY;
    const dist = Math.hypot(dx, dy);
    if (dist > this.aimDeadzonePx) {
      this.active.angle = Math.atan2(dy, dx);
      this.active.draggedAim = true;
      this.active.dragRatio = Math.min(1, dist / this.maxAimRadiusPx);
    }
    const inCancelZone = dy < this.cancelUpPx || dist > this.cancelRadiusPx;
    // Charge skills latch cancel permanently once dragged into the cancel zone.
    this.active.canceled = this.active.charge
      ? this.active.canceled || inCancelZone
      : inCancelZone;
    if (this.active.charge && this.active.canceled && !this.active.phaseDone) {
      this.active.phaseDone = true;
      this.onChargePhase?.(
        this.active.slot,
        'cancel',
        this.active.angle,
        Math.max(0, nowMs - this.active.startedAt),
      );
    }
    this.onAimChange?.({
      slot: this.active.slot,
      angle: this.active.angle,
      dragRatio: this.active.dragRatio,
      draggedAim: this.active.draggedAim,
      canceled: this.active.canceled,
    });
    return true;
  }

  pointerUp(event, nowMs = performance.now()) {
    if (isInvalidPointerId(event?.pointerId) || !this.active) return false;
    const id = event?.pointerId ?? 1;
    if (this.active.pointerId !== id) return false;
    const s = this.active;
    this.active = null;
    if (s.charge) {
      if (!s.phaseDone) {
        this.onChargePhase?.(
          s.slot,
          s.canceled ? 'cancel' : 'fire',
          s.angle,
          Math.max(0, nowMs - s.startedAt),
        );
      }
      return true;
    }
    if (!s.canceled) {
      this.onCast?.(s.slot, {
        angle: s.angle,
        dragRatio: s.dragRatio,
        draggedAim: s.draggedAim,
      });
    }
    return true;
  }

  pointerCancel(event, nowMs = performance.now()) {
    if (event?.pointerId !== undefined && isInvalidPointerId(event.pointerId)) return false;
    if (!this.active) return false;
    if (event?.pointerId !== undefined && this.active.pointerId !== event.pointerId) return false;
    const s = this.active;
    this.active = null;
    if (s.charge && !s.phaseDone) {
      this.onChargePhase?.(s.slot, 'cancel', s.angle, Math.max(0, nowMs - s.startedAt));
    }
    return true;
  }
}

export class PointerGestureController {
  constructor({
    minZoom = 0.65,
    maxZoom = 2.5,
    dragIntervalMs = 100,
    tapSlopPx = 10,
    longPressMs = 500,
    onUnlockAudio = null,
    onTapPrimary = null,
    onPrimaryRepeatPlan = null,
    onSecondaryContext = null,
    onLongPress = null,
    onCommitRoute = null,
    onDragStep = null,
    onReleaseRoute = null,
    onCancelHold = null,
    onZoom = null,
    onPointerHover = null,
  } = {}) {
    this.minZoom = minZoom;
    this.maxZoom = maxZoom;
    this.dragIntervalMs = dragIntervalMs;
    this.tapSlopPx = tapSlopPx;
    this.tapSlopSq = tapSlopPx * tapSlopPx;
    this.longPressMs = longPressMs;

    this.onUnlockAudio = onUnlockAudio;
    this.onTapPrimary = onTapPrimary;
    this.onPrimaryRepeatPlan = onPrimaryRepeatPlan;
    this.onSecondaryContext = onSecondaryContext;
    this.onLongPress = onLongPress;
    this.onCommitRoute = onCommitRoute;
    this.onDragStep = onDragStep;
    this.onReleaseRoute = onReleaseRoute;
    this.onCancelHold = onCancelHold;
    this.onZoom = onZoom;
    this.onPointerHover = onPointerHover;

    this.pointers = new Map();
    this.pinching = false;
    this.initialPinchDist = 0;
    this.initialPinchZoom = 1;
    this.activeDrag = null;
    this.primaryHold = null;
    this.lastDragAt = 0;
  }

  pointerDown(event, currentZoom = 1.25) {
    if (isInvalidPointerId(event?.pointerId)) return false;
    const pointerType = event?.pointerType ?? 'mouse';
    const button = event?.button ?? 0;
    if (pointerType === 'mouse' && button !== 0 && button !== 2) {
      return false;
    }
    this.onUnlockAudio?.();
    const id = event?.pointerId ?? 1;
    const now = event?.timeStamp ?? performance.now();
    const pt = { x: event.clientX, y: event.clientY, button, pointerType };
    this.pointers.set(id, pt);
    this.onPointerHover?.(pt.x, pt.y, pointerType);

    if (this.pointers.size >= 2) {
      // Entering two-finger pinch: cancel any active single-finger walk/hold immediately!
      const wasDispatched = Boolean(this.activeDrag?.dispatched);
      this.activeDrag = null;
      this.primaryHold = null;
      if (wasDispatched) {
        this.onCancelHold?.();
      }
      const [a, b] = [...this.pointers.values()];
      this.pinching = true;
      this.initialPinchDist = Math.max(8, Math.hypot(b.x - a.x, b.y - a.y));
      this.initialPinchZoom = currentZoom;
      return true;
    }

    if (this.pinching) return true;

    // Desktop right-click: player context menu first, otherwise pure movement!
    if (pointerType === 'mouse' && button === 2) {
      this.primaryHold = null;
      if (this.onSecondaryContext?.(pt.x, pt.y, event) === true) {
        this.activeDrag = null;
        return true;
      }
      this.activeDrag = {
        pointerId: id,
        pointerType,
        button: 2,
        startX: pt.x,
        startY: pt.y,
        x: pt.x,
        y: pt.y,
        startedAt: now,
        moved: false,
        dispatched: true,
        steered: false,
        longHandled: false,
      };
      this.lastDragAt = now;
      // Single right-click dispatches ONE persistent route immediately (no duplicate packet on release!).
      if (this.onCommitRoute) {
        this.onCommitRoute(pt.x, pt.y);
      } else {
        this.onDragStep?.(pt.x, pt.y);
      }
      return true;
    }

    // Desktop left-click: 5-stage primary arbitration + optional primary hold repeat (basic attack / sword beam)!
    if (pointerType === 'mouse' && button === 0) {
      const handled = this.onTapPrimary?.(pt.x, pt.y, event);
      if (handled) {
        this.activeDrag = null;
        const plan = this.onPrimaryRepeatPlan?.(pt.x, pt.y, handled);
        if (
          plan &&
          Number.isFinite(plan.firstDelayMs) &&
          plan.firstDelayMs > 0 &&
          Number.isFinite(plan.intervalMs) &&
          plan.intervalMs > 0 &&
          typeof plan.repeat === 'function'
        ) {
          this.primaryHold = {
            pointerId: id,
            x: pt.x,
            y: pt.y,
            nextAt: now + plan.firstDelayMs,
            intervalMs: plan.intervalMs,
            repeat: plan.repeat,
          };
        } else {
          this.primaryHold = null;
        }
        return true;
      }
      this.primaryHold = null;
      return true;
    }

    // Touch single-finger: defer tap vs drag (>10px deadzone escapes monster crowds!) vs 500ms long-press!
    this.primaryHold = null;
    this.activeDrag = {
      pointerId: id,
      pointerType: 'touch',
      button: 0,
      startX: pt.x,
      startY: pt.y,
      x: pt.x,
      y: pt.y,
      startedAt: now,
      moved: false,
      dispatched: false,
      steered: false,
      longHandled: false,
    };
    this.lastDragAt = now;
    return true;
  }

  pointerMove(event) {
    if (isInvalidPointerId(event?.pointerId)) return false;
    const id = event?.pointerId ?? 1;
    const pointerType = event?.pointerType ?? 'mouse';
    if (pointerType === 'mouse') {
      this.onPointerHover?.(event.clientX, event.clientY, pointerType);
    }
    if (this.primaryHold && this.primaryHold.pointerId === id) {
      this.primaryHold.x = event.clientX;
      this.primaryHold.y = event.clientY;
    }
    if (!this.pointers.has(id)) return false;
    const prev = this.pointers.get(id);
    const pt = { x: event.clientX, y: event.clientY, button: prev.button, pointerType: prev.pointerType };
    this.pointers.set(id, pt);

    if (this.pinching && this.pointers.size >= 2) {
      const [a, b] = [...this.pointers.values()];
      const dist = Math.max(8, Math.hypot(b.x - a.x, b.y - a.y));
      const scale = dist / this.initialPinchDist;
      const nextZoom = Math.max(
        this.minZoom,
        Math.min(this.maxZoom, this.initialPinchZoom * scale),
      );
      this.onZoom?.(nextZoom);
      return true;
    }

    if (this.activeDrag && this.activeDrag.pointerId === id) {
      const drag = this.activeDrag;
      if (drag.longHandled) return true;
      const now = event?.timeStamp ?? performance.now();
      drag.x = pt.x;
      drag.y = pt.y;
      const dx = pt.x - drag.startX;
      const dy = pt.y - drag.startY;
      if (dx * dx + dy * dy > this.tapSlopSq) {
        drag.moved = true;
        if (drag.pointerType === 'touch' && !drag.dispatched) {
          // Crossed 10px touch deadzone: commit ground drag immediately (never blocked by monster hitbox!).
          drag.dispatched = true;
          drag.steered = true;
          this.lastDragAt = now;
          this.onDragStep?.(pt.x, pt.y);
        }
      } else if (
        drag.pointerType === 'touch' &&
        !drag.dispatched &&
        now - drag.startedAt >= this.longPressMs
      ) {
        if (this.onLongPress?.(drag.startX, drag.startY) === true) {
          drag.longHandled = true;
        }
      }
      return true;
    }
    return false;
  }

  tick(nowMs) {
    if (this.primaryHold && nowMs >= this.primaryHold.nextAt) {
      this.primaryHold.nextAt = nowMs + this.primaryHold.intervalMs;
      if (!this.primaryHold.repeat(this.primaryHold.x, this.primaryHold.y)) {
        this.primaryHold = null;
      }
    }

    if (this.pinching || !this.activeDrag) return;
    const drag = this.activeDrag;
    if (drag.longHandled) return;

    // Stationary touch long-press (500ms) check:
    if (
      drag.pointerType === 'touch' &&
      !drag.moved &&
      !drag.dispatched &&
      nowMs - drag.startedAt >= this.longPressMs
    ) {
      if (this.onLongPress?.(drag.startX, drag.startY) === true) {
        drag.longHandled = true;
        return;
      }
      // If no menu claimed the 500ms hold, start continuous ground hold-walk!
      drag.dispatched = true;
      drag.steered = true;
      this.lastDragAt = nowMs;
      this.onDragStep?.(drag.x, drag.y);
      return;
    }

    if (!drag.dispatched) return;
    if (nowMs - this.lastDragAt >= this.dragIntervalMs) {
      // On desktop right-click, only stream Goal(2) updates if the cursor moved or held to steer.
      if (drag.pointerType === 'mouse' && !drag.moved && !this.onCommitRoute) {
        this.lastDragAt = nowMs;
        drag.steered = true;
        this.onDragStep?.(drag.x, drag.y);
      } else if (drag.moved || drag.pointerType === 'touch') {
        this.lastDragAt = nowMs;
        drag.steered = true;
        this.onDragStep?.(drag.x, drag.y);
      }
    }
  }

  pointerUp(event) {
    if (isInvalidPointerId(event?.pointerId)) return false;
    const id = event?.pointerId ?? 1;
    this.pointers.delete(id);
    if (this.primaryHold?.pointerId === id) {
      this.primaryHold = null;
    }

    if (this.pinching) {
      if (this.pointers.size === 0) {
        this.pinching = false;
      }
      return true;
    }

    if (this.activeDrag && this.activeDrag.pointerId === id) {
      const drag = this.activeDrag;
      this.activeDrag = null;
      if (drag.longHandled) return true;

      if (drag.pointerType === 'touch' && !drag.dispatched) {
        // Clean stationary tap (<10px, <500ms): arbitrate primary tap first, else 1-packet route!
        if (this.onTapPrimary?.(drag.x, drag.y, event)) {
          return true;
        }
        if (this.onCommitRoute) {
          this.onCommitRoute(drag.x, drag.y);
        } else {
          this.onReleaseRoute?.(drag.x, drag.y);
        }
        return true;
      }

      // Only promote to RouteGoal on release if intermediate Goal(2) drag steps were emitted
      // (or when legacy callers did not provide onCommitRoute).
      if (drag.steered || !this.onCommitRoute) {
        this.onReleaseRoute?.(drag.x, drag.y);
      }
      return true;
    }
    return false;
  }

  pointerCancel(event) {
    if (event?.pointerId !== undefined && isInvalidPointerId(event.pointerId)) return false;
    const id = event?.pointerId;
    if (id !== undefined) this.pointers.delete(id);
    else this.pointers.clear();

    if (id === undefined || this.primaryHold?.pointerId === id) {
      this.primaryHold = null;
    }

    const hadDispatchedDrag = Boolean(this.activeDrag?.dispatched);
    if (id === undefined || this.activeDrag?.pointerId === id) {
      this.activeDrag = null;
    }
    if (this.pointers.size === 0) this.pinching = false;
    if (hadDispatchedDrag) this.onCancelHold?.();
    return true;
  }

  get isDragging() {
    return Boolean(this.activeDrag?.dispatched) && !this.pinching;
  }
}
