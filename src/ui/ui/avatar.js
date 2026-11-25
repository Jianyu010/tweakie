// @ts-check
// Non-activating Desktop Companion avatar surface: 60fps HiDPI 2.5D/Live2D-style volumetric
// rigged cat companion with smooth spring-blended poses:
// - Still states: calm sitting (`idle`), fur cleaning/washing face (`grooming`), curled sleeping (`napping`)
// - Locomotion states: 4-legged natural walk (`walking`) and bounding feline gallop (`running`)
// - Interactive reactions: `curious`, `typing` (paw patting), `nod`, `alert`, and hover petting.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{
 *   animation: string,
 *   dock: string | null,
 *   snoozed: boolean,
 *   facing?: number,
 *   speed?: number
 * }} AvatarView
 */

const btn = /** @type {HTMLButtonElement} */ (document.getElementById("avatar-btn"));
const canvas = /** @type {HTMLCanvasElement} */ (document.getElementById("cat-canvas"));
const ctx = /** @type {CanvasRenderingContext2D} */ (canvas.getContext("2d"));

const LOGICAL_SIZE = 72;
let dpr = Math.max(2, Math.min(3, window.devicePixelRatio || 2));

function syncCanvasResolution() {
  dpr = Math.max(2, Math.min(3, window.devicePixelRatio || 2));
  const px = Math.round(LOGICAL_SIZE * dpr);
  if (canvas.width !== px || canvas.height !== px) {
    canvas.width = px;
    canvas.height = px;
  }
}
syncCanvasResolution();
window.addEventListener("resize", syncCanvasResolution);

// Live state from Rust CompanionCoordinator + AvatarMotionController
let serverAnim = "idle";
let serverSnoozed = false;
let targetFacing = -1; // -1 = left, +1 = right
let currentSpeed = 0;
let lastActiveTimeSec = performance.now() / 1000;
// When the server animation changed: the teleport phases are timed from this, matching the
// Rust TELEPORT_OUT_MS / TELEPORT_IN_MS constants.
let animChangedAtSec = performance.now() / 1000;
let lastMode = "";
// Teleport body fade. Every explicit per-layer globalAlpha multiplies this base; otherwise the
// stripes, bib and seated paws reset globalAlpha and stay opaque while the cat fades out.
let bodyAlpha = 1;
// Last rendered teleport body transform, so cancelling mid-flight can ramp back smoothly.
let lastTpAlpha = 1;
let lastTpScale = 1;
let cancelFromAlpha = 1;
let cancelFromScale = 1;
let cancelAtSec = -Infinity;

// Pointer interaction state
let isHovered = false;
let pointerX = 0; // -1 .. +1 relative to avatar center
let pointerY = 0; // -1 .. +1 relative to avatar center
let petStrokeAccum = 0;
let lastPetTimeSec = -10;

// Continuous spring-interpolated Live2D / 3D rig parameters
const pose = {
  facing: -1.0,        // -1 (left) .. +1 (right)
  locoBlend: 0.0,      // 0 = seated/curled, 1 = quadruped walking/running
  runBlend: 0.0,       // 0 = walk gait, 1 = gallop/bound gait
  napBlend: 0.0,       // 0 = awake, 1 = curled sleeping loaf
  groomBlend: 0.0,     // 0 = normal, 1 = licking paw & washing ear/cheek
  typingBlend: 0.0,    // 0 = normal, 1 = alternating paw taps
  alertBlend: 0.0,     // 0 = normal, 1 = startled hop
  curiousBlend: 0.0,   // 0 = normal, 1 = perked curious lean
  headYaw: 0.0,        // -1 .. +1 (3D horizontal turn parallax)
  headPitch: 0.0,      // -1 .. +1 (3D vertical nod parallax)
  headRoll: 0.0,       // radians (cute head tilt)
  eyeOpen: 1.0,        // 0 = closed, 1 = normal open, 1.2 = wide
  eyeHappy: 0.0,       // 0 = normal jewel eye, 1 = happy curved ^ ^ arc
  pupilX: 0.0,         // -1 .. +1 gaze offset
  pupilY: 0.0,         // -1 .. +1 gaze offset
  pupilSize: 1.0,      // 0.8 .. 1.35 pupil dilation
  earLeftPerk: 0.0,    // radians offset
  earRightPerk: 0.0,   // radians offset
  stridePhase: 0.0,    // continuous leg cycle phase (radians)
  tailPhase: 0.0,      // continuous tail wave phase (radians)
  tpOutT: 0.0,         // 0..1 cross-display departure progress
  tpInT: 0.0,          // 0..1 cross-display arrival progress
};

/** @type {Array<{ x: number, y: number, vx: number, vy: number, life: number, maxLife: number, kind: "zzz" | "heart" | "dust" | "spark" | "ring", label?: string }>} */
const particles = [];
let nextZzzAtSec = 0;
let nextHeartAtSec = 0;
let nextDustAtSec = 0;
let nextBlinkAtSec = 2.4;
let blinkEndAtSec = 0;
let nextEarTwitchAtSec = 3.1;
let earTwitchEndAtSec = 0;
let earTwitchSide = 1;

/** @param {number} a @param {number} b @param {number} t */
function lerp(a, b, t) {
  return a + (b - a) * t;
}

/** @param {number} current @param {number} target @param {number} lambda @param {number} dt */
function damp(current, target, lambda, dt) {
  return lerp(current, target, 1 - Math.exp(-lambda * dt));
}

/** @param {number} t */
function easeInCubic(t) {
  return t * t * t;
}

/** @param {number} t */
function easeOutBack(t) {
  const c1 = 1.70158;
  const c3 = c1 + 1;
  return 1 + c3 * Math.pow(t - 1, 3) + c1 * Math.pow(t - 1, 2);
}

/** @param {AvatarView} state */
function renderState(state) {
  // The window is created hidden and shown later by Rust. Do not rely only on the load-time and
  // visibilitychange calls to start the animation driver: a platform that does not deliver a
  // visibility change for that show would leave the always-on cat as a blank canvas.
  syncLoopState();
  const nowSec = performance.now() / 1000;
  const prevAnim = serverAnim;
  serverAnim = state.animation || "idle";
  serverSnoozed = Boolean(state.snoozed);
  if (serverAnim !== prevAnim) {
    animChangedAtSec = nowSec;
  }
  if (typeof state.facing === "number" && state.facing !== 0) {
    targetFacing = state.facing < 0 ? -1 : 1;
  }
  if (typeof state.speed === "number") {
    currentSpeed = state.speed;
  }
  if (
    serverAnim !== "idle" &&
    serverAnim !== "grooming" &&
    serverAnim !== "napping" &&
    serverAnim !== prevAnim
  ) {
    lastActiveTimeSec = nowSec;
  }
  btn.dataset.anim = serverAnim;
  btn.dataset.snoozed = serverSnoozed ? "true" : "false";
  btn.dataset.facing = String(targetFacing);
  btn.title = serverSnoozed
    ? t("avatar.tooltip.snoozed", "Ask Tweakie (Cat is napping — bubbles snoozed)")
    : t("avatar.tooltip.ask", "Ask Tweakie");
}

btn.addEventListener("mouseenter", () => {
  isHovered = true;
});

btn.addEventListener("mousemove", (e) => {
  const rect = btn.getBoundingClientRect();
  const nx = ((e.clientX - rect.left) / Math.max(1, rect.width) - 0.5) * 2;
  const ny = ((e.clientY - rect.top) / Math.max(1, rect.height) - 0.5) * 2;
  const moveDelta = Math.hypot(nx - pointerX, ny - pointerY);
  pointerX = Math.max(-1, Math.min(1, nx));
  pointerY = Math.max(-1, Math.min(1, ny));
  if (moveDelta > 0.04) {
    petStrokeAccum = Math.min(3.5, petStrokeAccum + moveDelta * 1.6);
    lastPetTimeSec = performance.now() / 1000;
  }
});

btn.addEventListener("mouseleave", () => {
  isHovered = false;
  pointerX = 0;
  pointerY = 0;
});

btn.addEventListener("click", () => {
  invoke("companion_avatar_click");
});

/**
 * Resolves the effective cat behavior mode at timestamp `tSec`, combining server commands,
 * autonomous idle life-cycle (sitting -> cleaning fur -> napping), and hover interactions.
 * @param {number} tSec
 */
function resolveEffectiveMode(tSec) {
  if (serverAnim === "teleport-out" || serverAnim === "teleport-in") {
    return serverAnim;
  }
  if (
    serverAnim === "running" ||
    serverAnim === "walking" ||
    serverAnim === "moving"
  ) {
    if (serverAnim === "running" || currentSpeed >= 290) {
      return "running";
    }
    return "walking";
  }
  if (
    serverAnim === "alert" ||
    serverAnim === "typing" ||
    serverAnim === "nod" ||
    serverAnim === "curious"
  ) {
    return serverAnim;
  }
  if (isHovered) {
    return petStrokeAccum > 0.7 ? "petted" : "curious";
  }
  if (serverSnoozed || serverAnim === "napping") {
    return "napping";
  }
  if (serverAnim === "grooming") {
    return "grooming";
  }
  // Autonomous idle life-cycle when serverAnim === "idle":
  const idleElapsed = tSec - lastActiveTimeSec;
  if (idleElapsed >= 26.0) {
    return "napping";
  }
  const cyclePos = idleElapsed % 14.0;
  if (cyclePos >= 7.2 && cyclePos < 11.4) {
    return "grooming";
  }
  return "idle";
}

/**
 * One dust/spark ring at the paws. The departure gets a small implosion burst, the arrival a
 * larger radial spray. Reduced motion keeps the pose change only.
 * @param {boolean} arriving
 */
function spawnTeleportBurst(arriving) {
  if (reduceMotion) {
    return;
  }
  const cx = 36;
  const cy = 56;
  // The departure burst must be dead before Rust moves the window at TELEPORT_OUT_MS (180 ms):
  // the webview handles the swap event asynchronously, so anything still alive would paint at
  // the destination for a frame or two. The arrival burst plays at the destination and can
  // breathe.
  particles.push({
    x: cx,
    y: cy,
    vx: 0,
    vy: 0,
    life: 0,
    maxLife: arriving ? 0.34 : 0.14,
    kind: "ring",
  });
  const count = arriving ? 14 : 8;
  for (let i = 0; i < count; i += 1) {
    const angle = (Math.PI * 2 * i) / count + Math.random() * 0.4;
    const speed = arriving ? 22 + Math.random() * 20 : 10 + Math.random() * 12;
    particles.push({
      x: cx + Math.cos(angle) * 4,
      y: cy + Math.sin(angle) * 2,
      vx: Math.cos(angle) * speed,
      vy: Math.sin(angle) * speed * 0.6 - (arriving ? 16 : 4),
      life: 0,
      maxLife: arriving ? 0.3 + Math.random() * 0.25 : 0.1 + Math.random() * 0.06,
      kind: "spark",
    });
  }
}

/**
 * Advances all continuous pose springs and particle systems by `dt` seconds.
 * @param {number} tSec
 * @param {number} dt
 */
function stepSimulation(tSec, dt) {
  // Decay petting accumulator smoothly
  petStrokeAccum = Math.max(0, petStrokeAccum - dt * 0.65);

  const mode = resolveEffectiveMode(tSec);
  const isWalking = mode === "walking";
  const isRunning = mode === "running";
  const isLocomoting = isWalking || isRunning;
  const isNapping = mode === "napping";
  const isGrooming = mode === "grooming";
  const isTyping = mode === "typing";
  const isAlert = mode === "alert";
  const isCurious = mode === "curious";
  const isNod = mode === "nod";
  const isPetted = mode === "petted";
  const isTpOut = mode === "teleport-out";
  const isTpIn = mode === "teleport-in";
  const isTeleporting = isTpOut || isTpIn;
  const tpElapsed = Math.max(0, tSec - animChangedAtSec);
  pose.tpOutT = isTpOut ? Math.min(1, tpElapsed / 0.18) : 0;
  pose.tpInT = isTpIn ? Math.min(1, tpElapsed / 0.25) : 0;

  // 1. Blend macro posture weights smoothly. A teleport drops the locomotion/idle posture at
  // once so the shrink/pop reads as one motion instead of a half-sitting slide.
  pose.facing = damp(
    pose.facing,
    targetFacing,
    isTeleporting ? 24 : isLocomoting ? 18 : 10,
    dt
  );
  if (isTeleporting) {
    pose.locoBlend = 0;
    pose.runBlend = 0;
    pose.napBlend = 0;
    pose.groomBlend = 0;
    pose.typingBlend = 0;
    pose.alertBlend = 0;
    pose.curiousBlend = 0;
  } else {
    pose.locoBlend = damp(pose.locoBlend, isLocomoting ? 1.0 : 0.0, 14, dt);
    pose.runBlend = damp(pose.runBlend, isRunning ? 1.0 : 0.0, 12, dt);
    pose.napBlend = damp(pose.napBlend, isNapping ? 1.0 : 0.0, 6.5, dt);
    pose.groomBlend = damp(pose.groomBlend, isGrooming ? 1.0 : 0.0, 8.5, dt);
    pose.typingBlend = damp(pose.typingBlend, isTyping ? 1.0 : 0.0, 14, dt);
    pose.alertBlend = damp(pose.alertBlend, isAlert ? 1.0 : 0.0, 16, dt);
    pose.curiousBlend = damp(pose.curiousBlend, isCurious ? 1.0 : 0.0, 11, dt);
  }

  // 2. Advance locomotion stride phase proportional to actual ground speed
  const effectiveSpeed = isRunning
    ? Math.max(340, currentSpeed || 440)
    : isWalking
    ? Math.max(180, currentSpeed || 220)
    : 0;
  const strideFreq = isRunning
    ? 14.5 + (effectiveSpeed - 340) * 0.015
    : isWalking
    ? 9.2 + (effectiveSpeed - 180) * 0.018
    : 3.0;
  pose.stridePhase = (pose.stridePhase + dt * strideFreq) % (Math.PI * 200);

  // 3. Tail wave speed varies by mood
  const tailSpeed = isRunning
    ? 14.0
    : isWalking
    ? 7.5
    : isCurious || isAlert
    ? 6.2
    : isNapping
    ? 1.1
    : 2.6;
  pose.tailPhase = (pose.tailPhase + dt * tailSpeed) % (Math.PI * 200);

  // 4. 3D Head Yaw, Pitch, Roll targets
  let targetYaw = Math.sin(tSec * 1.1) * 0.22 + Math.cos(tSec * 0.47) * 0.14;
  let targetPitch = Math.sin(tSec * 1.6) * 0.08;
  let targetRoll = Math.sin(tSec * 0.9) * 0.05;

  if (isTpOut) {
    // Tuck down and look toward the destination before the poof.
    targetYaw = targetFacing * 0.12;
    targetPitch = 0.24;
    targetRoll = 0;
  } else if (isTpIn) {
    // Look up and around after landing.
    targetYaw = Math.sin(tSec * 9.0) * 0.18;
    targetPitch = -0.26;
    targetRoll = 0;
  } else if (isHovered) {
    targetYaw = pointerX * 0.72;
    targetPitch = pointerY * 0.55;
    targetRoll = pointerX * 0.16;
    if (isPetted) {
      targetRoll = Math.sin(tSec * 6.5) * 0.18 + pointerX * 0.15;
      targetPitch = -0.12;
    }
  } else if (isLocomoting) {
    targetYaw = targetFacing * (isRunning ? 0.85 : 0.68);
    targetPitch = isRunning
      ? Math.cos(pose.stridePhase) * 0.16 - 0.08
      : Math.sin(pose.stridePhase * 2) * 0.1;
    targetRoll = 0;
  } else if (isGrooming) {
    // Tilt head toward the raised washing paw and nod rhythmically with each lick stroke
    const lickCycle = tSec * 6.8;
    targetYaw = 0.36;
    targetPitch = 0.18 + Math.sin(lickCycle) * 0.18;
    targetRoll = 0.26 + Math.cos(lickCycle) * 0.08;
  } else if (isNapping) {
    targetYaw = 0.15;
    targetPitch = 0.45;
    targetRoll = -0.18;
  } else if (isCurious) {
    targetYaw = Math.sin(tSec * 3.8) * 0.48;
    targetPitch = -0.18;
    targetRoll = Math.sin(tSec * 2.9) * 0.24;
  } else if (isNod) {
    targetYaw = 0;
    targetPitch = Math.sin(tSec * 15.0) * 0.42;
    targetRoll = 0;
  } else if (isTyping) {
    targetYaw = Math.sin(tSec * 8.0) * 0.25;
    targetPitch = Math.abs(Math.sin(tSec * 14.0)) * 0.24;
    targetRoll = Math.sin(tSec * 7.0) * 0.12;
  } else if (isAlert) {
    targetYaw = 0;
    targetPitch = -0.28;
    targetRoll = 0;
  }

  pose.headYaw = damp(pose.headYaw, targetYaw, 12, dt);
  pose.headPitch = damp(pose.headPitch, targetPitch, 12, dt);
  pose.headRoll = damp(pose.headRoll, targetRoll, 12, dt);

  // 5. Natural blinking & eye expression
  if (tSec >= nextBlinkAtSec) {
    blinkEndAtSec = tSec + 0.13;
    // Occasional cute double-blink
    nextBlinkAtSec = tSec + (Math.random() < 0.22 ? 0.28 : 2.6 + Math.random() * 2.4);
  }
  const isBlinking = tSec < blinkEndAtSec;

  let targetEyeOpen = isBlinking ? 0.05 : 1.0;
  let targetEyeHappy = 0.0;
  let targetPupilSize = 1.0;

  if (isTpOut) {
    targetEyeOpen = 0.04;
    targetEyeHappy = 0.0;
    targetPupilSize = 0.8;
  } else if (isTpIn) {
    targetEyeOpen = 1.24;
    targetEyeHappy = 0.0;
    targetPupilSize = 1.2;
  } else if (isNapping) {
    targetEyeOpen = 0.0;
    targetEyeHappy = 0.25;
  } else if (isGrooming || isPetted || isNod) {
    targetEyeOpen = 0.15;
    targetEyeHappy = 1.0;
  } else if (isCurious) {
    targetEyeOpen = isBlinking ? 0.08 : 1.16;
    targetPupilSize = 1.28;
  } else if (isAlert) {
    targetEyeOpen = 1.26;
    targetPupilSize = 0.82;
  }

  pose.eyeOpen = damp(pose.eyeOpen, targetEyeOpen, isBlinking ? 38 : 22, dt);
  pose.eyeHappy = damp(pose.eyeHappy, targetEyeHappy, 14, dt);
  pose.pupilSize = damp(pose.pupilSize, targetPupilSize, 12, dt);
  pose.pupilX = damp(pose.pupilX, targetYaw * 0.85, 18, dt);
  pose.pupilY = damp(pose.pupilY, targetPitch * 0.85, 18, dt);

  // 6. Independent ear twitches & aerodynamic ear sweep
  if (tSec >= nextEarTwitchAtSec) {
    earTwitchSide = Math.random() < 0.5 ? -1 : 1;
    earTwitchEndAtSec = tSec + 0.22;
    nextEarTwitchAtSec = tSec + 2.8 + Math.random() * 3.5;
  }
  const twitchImpulse =
    tSec < earTwitchEndAtSec ? Math.sin((earTwitchEndAtSec - tSec) * 28) * 0.32 : 0;

  let leftEarTarget = earTwitchSide < 0 ? twitchImpulse : 0;
  let rightEarTarget = earTwitchSide > 0 ? twitchImpulse : 0;
  if (isTpOut) {
    // Ears flatten into the crouch before the poof.
    leftEarTarget -= 0.48;
    rightEarTarget -= 0.48;
  } else if (isTpIn) {
    // Ears pop up on arrival.
    leftEarTarget += 0.24;
    rightEarTarget += 0.24;
  } else if (isRunning) {
    // Ears sweep back when running fast
    leftEarTarget -= 0.34;
    rightEarTarget -= 0.34;
  } else if (isCurious || isAlert) {
    leftEarTarget += 0.18;
    rightEarTarget += 0.18;
  } else if (isGrooming) {
    // Right ear bends down cutely when the paw brushes over it
    const brushDown = Math.max(0, Math.sin(tSec * 6.8));
    rightEarTarget -= brushDown * 0.42;
  } else if (isNapping) {
    leftEarTarget -= 0.2;
    rightEarTarget -= 0.2;
  }
  pose.earLeftPerk = damp(pose.earLeftPerk, leftEarTarget, 18, dt);
  pose.earRightPerk = damp(pose.earRightPerk, rightEarTarget, 18, dt);

  // 7. Spawn ambient particles (Zzz when napping, hearts when petted/nodding, dust when running)
  // A teleport gets one burst at each phase start rather than a per-frame emitter.
  if (mode !== lastMode) {
    const wasTeleporting = lastMode === "teleport-out" || lastMode === "teleport-in";
    const isTeleportingNow = mode === "teleport-out" || mode === "teleport-in";
    if (wasTeleporting && !isTeleportingNow) {
      // A mid-flight cancel used to snap. Ramp back from the last teleport frame instead.
      cancelFromAlpha = lastTpAlpha;
      cancelFromScale = lastTpScale;
      cancelAtSec = tSec;
    }
    if (isTeleportingNow) {
      // A new teleport owns the pose; any unfinished cancel ramp ends here.
      cancelAtSec = -Infinity;
      // The window moves between phases, so the previous phase's sparks must not replay there.
      for (let i = particles.length - 1; i >= 0; i -= 1) {
        if (particles[i].kind === "spark" || particles[i].kind === "ring") {
          particles.splice(i, 1);
        }
      }
      spawnTeleportBurst(mode === "teleport-in");
    }
    lastMode = mode;
  }
  if (pose.napBlend > 0.65 && tSec >= nextZzzAtSec) {
    nextZzzAtSec = tSec + 1.35;
    particles.push({
      x: 42 + pose.facing * 6,
      y: 34,
      vx: 5 + Math.random() * 4,
      vy: -13 - Math.random() * 3,
      life: 0,
      maxLife: 1.8,
      kind: "zzz",
      label: Math.random() < 0.5 ? "z" : "Z",
    });
  }
  if ((isPetted || isNod) && tSec >= nextHeartAtSec) {
    nextHeartAtSec = tSec + 0.55;
    particles.push({
      x: 36 + (Math.random() - 0.5) * 18,
      y: 20,
      vx: (Math.random() - 0.5) * 8,
      vy: -16 - Math.random() * 5,
      life: 0,
      maxLife: 1.0,
      kind: "heart",
    });
  }
  if (pose.runBlend > 0.45 && tSec >= nextDustAtSec) {
    nextDustAtSec = tSec + 0.12;
    particles.push({
      x: 36 - pose.facing * 14 + (Math.random() - 0.5) * 4,
      y: 59 + (Math.random() - 0.5) * 2,
      vx: -pose.facing * (18 + Math.random() * 12),
      vy: -4 - Math.random() * 5,
      life: 0,
      maxLife: 0.42,
      kind: "dust",
    });
  }

  for (let i = particles.length - 1; i >= 0; i--) {
    const p = particles[i];
    p.life += dt;
    if (p.life >= p.maxLife) {
      particles.splice(i, 1);
      continue;
    }
    p.x += p.vx * dt;
    p.y += p.vy * dt;
  }
}

// ============================================================================
// 2.5D / Live2D Volumetric Cat Drawing Primitives
// ============================================================================

const PALETTE = {
  coatLight: "#fff6ea",
  coatMid: "#fbd3a7",
  coatWarm: "#f2a663",
  coatDeep: "#d97f3e",
  coatShadow: "#b55e25",
  stripe: "#c86c2d",
  cream: "#fffaf3",
  creamShadow: "#eddcc9",
  earInner: "#ff9eb5",
  earInnerDeep: "#e87692",
  nose: "#ff7e9d",
  mouth: "#733a26",
  blush: "rgba(255, 130, 158, 0.42)",
  eyeBase: "#243b4a",
  eyeIrisUpper: "#388299",
  eyeIrisLower: "#6ce0d4",
  pupil: "#16222b",
  outline: "rgba(92, 46, 22, 0.72)",
};

/**
 * Draws a 3D shaded articulated cat tail using a cubic Bezier spine with tapered width.
 * @param {number} baseX
 * @param {number} baseY
 * @param {number} dirX
 * @param {number} liftY
 * @param {number} wavePhase
 * @param {number} napCurl
 * @param {number} runStream
 */
function drawArticulatedTail(baseX, baseY, dirX, liftY, wavePhase, napCurl, runStream) {
  ctx.save();
  const s1 = Math.sin(wavePhase);
  const s2 = Math.sin(wavePhase - 1.2);

  // Compute control points blending between upright sway, running stream, and sleeping wrap
  const c1x = lerp(
    baseX + dirX * (8 + runStream * 6),
    baseX - dirX * 10,
    napCurl
  );
  const c1y = lerp(
    baseY - (10 - runStream * 6) + s1 * 3.5 + liftY,
    baseY + 7,
    napCurl
  );
  const tipX = lerp(
    baseX + dirX * (15 + runStream * 7) + s2 * 4.5,
    baseX - dirX * 18,
    napCurl
  );
  const tipY = lerp(
    baseY - (19 - runStream * 13) + s2 * 4.5 + liftY,
    baseY + 5,
    napCurl
  );

  // Outer fur shadow stroke
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  ctx.beginPath();
  ctx.moveTo(baseX, baseY);
  ctx.quadraticCurveTo(c1x, c1y, tipX, tipY);
  ctx.strokeStyle = PALETTE.outline;
  ctx.lineWidth = 7.4;
  ctx.stroke();

  // Warm 3D shaded tail body
  const grad = ctx.createLinearGradient(baseX, baseY, tipX, tipY);
  grad.addColorStop(0, PALETTE.coatDeep);
  grad.addColorStop(0.65, PALETTE.coatWarm);
  grad.addColorStop(1, PALETTE.cream);
  ctx.strokeStyle = grad;
  ctx.lineWidth = 5.6;
  ctx.stroke();
  ctx.restore();
}

/**
 * Draws one articulated 2-segment cat leg (thigh/shoulder -> knee/ankle -> paw with toe beans).
 * @param {number} hipX
 * @param {number} hipY
 * @param {number} phase
 * @param {number} facing
 * @param {number} runBlend
 * @param {boolean} isFront
 * @param {boolean} isFarSide
 */
function drawQuadrupedLeg(hipX, hipY, phase, facing, runBlend, isFront, isFarSide) {
  const strideRadiusX = lerp(5.2, 8.8, runBlend);
  const liftHeight = lerp(3.4, 6.2, runBlend);

  const swing = Math.sin(phase);
  const lift = Math.max(0, Math.cos(phase));

  const pawX = hipX + swing * strideRadiusX * facing;
  const pawY = hipY + 10.5 - lift * liftHeight;

  // Knee bends naturally in the direction of joint anatomy
  const bendDir = isFront ? -facing : facing;
  const midX = (hipX + pawX) * 0.5 + bendDir * (1.8 + lift * 1.4);
  const midY = (hipY + pawY) * 0.5 - lift * 1.6;

  ctx.save();
  ctx.lineCap = "round";
  ctx.lineJoin = "round";

  // Outline
  ctx.beginPath();
  ctx.moveTo(hipX, hipY);
  ctx.quadraticCurveTo(midX, midY, pawX, pawY);
  ctx.strokeStyle = PALETTE.outline;
  ctx.lineWidth = 6.2;
  ctx.stroke();

  // Volumetric leg fill (far legs are darker for 3D depth separation)
  ctx.strokeStyle = isFarSide ? PALETTE.coatDeep : PALETTE.coatMid;
  ctx.lineWidth = 4.5;
  ctx.stroke();

  // White sock paw tip
  ctx.beginPath();
  ctx.arc(pawX + facing * 0.7, pawY, 2.5, 0, Math.PI * 2);
  ctx.fillStyle = isFarSide ? PALETTE.creamShadow : PALETTE.cream;
  ctx.fill();
  ctx.restore();
}

/**
 * Draws the cat's torso across sitting, curled napping, and quadruped walking/running poses.
 * @param {number} cx
 * @param {number} cy
 * @param {number} breath
 */
function drawTorsoAndPaws(cx, cy, breath) {
  const loco = pose.locoBlend;
  const nap = pose.napBlend;
  const run = pose.runBlend;
  const facing = pose.facing >= 0 ? 1 : -1;

  // Quadruped spine flexion during bounding run
  const spineBounce =
    loco *
    (run > 0.3
      ? Math.sin(pose.stridePhase) * 2.4
      : Math.abs(Math.sin(pose.stridePhase)) * 1.1);

  const bodyX = cx - facing * loco * 2.0;
  const bodyY = cy + 12 + nap * 4.5 + spineBounce;

  // 1. Tail behind torso (except when curled around the front in nap mode)
  const tailBaseX = bodyX - facing * lerp(8, 12, loco);
  const tailBaseY = bodyY + lerp(3, -2, loco);
  if (nap < 0.6) {
    drawArticulatedTail(
      tailBaseX,
      tailBaseY,
      -facing,
      loco * 4,
      pose.tailPhase,
      nap,
      run * loco
    );
  }

  // 2. Far-side quadruped legs (drawn behind torso when walking/running)
  if (loco > 0.08) {
    ctx.save();
    ctx.globalAlpha = Math.min(1, loco * 1.25) * bodyAlpha;
    const hipBackX = bodyX - facing * 7.5;
    const hipFrontX = bodyX + facing * 7.5;
    const hipY = bodyY + 1.5;

    // In walk: diagonal 4-beat phases; in run: bounding gallop phases
    const backFarPhase = lerp(pose.stridePhase + Math.PI * 0.5, pose.stridePhase + 0.45, run);
    const frontFarPhase = lerp(pose.stridePhase + Math.PI * 1.5, pose.stridePhase + Math.PI + 0.45, run);

    drawQuadrupedLeg(hipBackX, hipY, backFarPhase, facing, run, false, true);
    drawQuadrupedLeg(hipFrontX, hipY, frontFarPhase, facing, run, true, true);
    ctx.restore();
  }

  // 3. Main 3D shaded torso
  ctx.save();
  const rx = lerp(lerp(13.5, 16.5, nap), 14.8 + run * 2.2, loco) + breath * 0.5;
  const ry = lerp(lerp(12.2, 9.2, nap), 8.6 - run * 0.8, loco) + breath * 0.4;
  const torsoTilt = loco * facing * (run > 0.3 ? Math.cos(pose.stridePhase) * 0.14 : 0.04);

  ctx.translate(bodyX, bodyY);
  ctx.rotate(torsoTilt);

  // Torso contour
  ctx.beginPath();
  ctx.ellipse(0, 0, rx, ry, 0, 0, Math.PI * 2);
  const bodyGrad = ctx.createRadialGradient(-rx * 0.28, -ry * 0.35, 2, 0, 0, rx * 1.15);
  bodyGrad.addColorStop(0, PALETTE.coatLight);
  bodyGrad.addColorStop(0.55, PALETTE.coatMid);
  bodyGrad.addColorStop(0.88, PALETTE.coatWarm);
  bodyGrad.addColorStop(1, PALETTE.coatDeep);
  ctx.fillStyle = bodyGrad;
  ctx.fill();
  ctx.lineWidth = 1.35;
  ctx.strokeStyle = PALETTE.outline;
  ctx.stroke();

  // Cute caramel tabby stripes on the back
  ctx.fillStyle = PALETTE.stripe;
  ctx.globalAlpha = 0.55 * bodyAlpha;
  for (let i = -1; i <= 1; i++) {
    ctx.beginPath();
    ctx.ellipse(
      -facing * 3 + i * 3.5,
      -ry + 2.2,
      1.4,
      3.4,
      facing * 0.2,
      0,
      Math.PI * 2
    );
    ctx.fill();
  }
  ctx.globalAlpha = bodyAlpha;

  // Fluffy cream chest bib
  ctx.beginPath();
  ctx.ellipse(
    facing * lerp(2.2, 6.5, loco),
    lerp(-1.5, -0.5, loco),
    rx * 0.58,
    ry * 0.68,
    0,
    0,
    Math.PI * 2
  );
  const chestGrad = ctx.createRadialGradient(0, -3, 1, 0, 0, rx * 0.65);
  chestGrad.addColorStop(0, "#ffffff");
  chestGrad.addColorStop(1, PALETTE.cream);
  ctx.fillStyle = chestGrad;
  ctx.fill();
  ctx.restore();

  // 4. Near-side quadruped legs (when walking/running)
  if (loco > 0.08) {
    ctx.save();
    ctx.globalAlpha = Math.min(1, loco * 1.25) * bodyAlpha;
    const hipBackX = bodyX - facing * 6.5;
    const hipFrontX = bodyX + facing * 8.2;
    const hipY = bodyY + 2.0;

    const backNearPhase = pose.stridePhase;
    const frontNearPhase = lerp(pose.stridePhase + Math.PI, pose.stridePhase + Math.PI, run);

    drawQuadrupedLeg(hipBackX, hipY, backNearPhase, facing, run, false, false);
    drawQuadrupedLeg(hipFrontX, hipY, frontNearPhase, facing, run, true, false);
    ctx.restore();
  }

  // 5. Seated / Napping / Typing front paws (when not walking/running)
  const sitAlpha = 1 - loco;
  if (sitAlpha > 0.05) {
    ctx.save();
    ctx.globalAlpha = sitAlpha * bodyAlpha;

    const leftTap = pose.typingBlend * Math.max(0, Math.sin(pose.stridePhase * 3.5)) * 4.5;
    const rightTap = pose.typingBlend * Math.max(0, -Math.sin(pose.stridePhase * 3.5)) * 4.5;

    // Left front paw resting on ground
    const lpX = bodyX - 5.5;
    const lpY = bodyY + ry - 1.5 - leftTap;
    drawSeatedPaw(lpX, lpY);

    // Right front paw (stays on ground unless raised for grooming!)
    if (pose.groomBlend < 0.92) {
      ctx.save();
      ctx.globalAlpha = sitAlpha * (1 - pose.groomBlend) * bodyAlpha;
      const rpX = bodyX + 5.5;
      const rpY = bodyY + ry - 1.5 - rightTap;
      drawSeatedPaw(rpX, rpY);
      ctx.restore();
    }
    ctx.restore();
  }

  // 6. When curled up napping, wrap the tail snugly around the front of the body
  if (nap >= 0.6) {
    drawArticulatedTail(tailBaseX, tailBaseY, -facing, 0, pose.tailPhase, nap, 0);
  }
}

/**
 * Draws a cute plump seated front paw with subtle toe lines.
 * @param {number} x
 * @param {number} y
 */
function drawSeatedPaw(x, y) {
  ctx.beginPath();
  ctx.ellipse(x, y, 4.4, 3.1, 0, 0, Math.PI * 2);
  ctx.fillStyle = PALETTE.cream;
  ctx.fill();
  ctx.lineWidth = 1.2;
  ctx.strokeStyle = PALETTE.outline;
  ctx.stroke();

  // Toe bean dividers
  ctx.beginPath();
  ctx.moveTo(x - 1.3, y + 0.6);
  ctx.lineTo(x - 1.3, y + 2.6);
  ctx.moveTo(x + 1.3, y + 0.6);
  ctx.lineTo(x + 1.3, y + 2.6);
  ctx.strokeStyle = "rgba(115, 58, 38, 0.45)";
  ctx.lineWidth = 0.9;
  ctx.stroke();
}

/**
 * Draws a 3D ear with inner pink conch, ear fluff tuft, and independent rotation.
 * @param {number} side -1 for left ear, +1 for right ear
 * @param {number} yaw
 * @param {number} perkAngle
 */
function drawCatEar(side, yaw, perkAngle) {
  ctx.save();
  // 3D parallax: when head turns toward `side`, that ear shifts slightly outward; far ear shifts inward
  const earBaseX = side * 11.2 - yaw * 2.2;
  const earBaseY = -10.2;
  ctx.translate(earBaseX, earBaseY);
  ctx.rotate(side * (0.28 + perkAngle) + yaw * 0.08);

  // Outer ear triangle with rounded tip
  ctx.beginPath();
  ctx.moveTo(-side * 5.8, 2.5);
  ctx.quadraticCurveTo(side * 1.5, -10.5, side * 4.5, -11.2);
  ctx.quadraticCurveTo(side * 7.8, -2.5, side * 5.2, 5.2);
  ctx.closePath();

  const earGrad = ctx.createLinearGradient(0, -11, 0, 5);
  earGrad.addColorStop(0, PALETTE.coatDeep);
  earGrad.addColorStop(0.55, PALETTE.coatWarm);
  earGrad.addColorStop(1, PALETTE.coatMid);
  ctx.fillStyle = earGrad;
  ctx.fill();
  ctx.lineWidth = 1.3;
  ctx.strokeStyle = PALETTE.outline;
  ctx.stroke();

  // Soft pink inner ear
  ctx.beginPath();
  ctx.moveTo(-side * 3.0, 2.0);
  ctx.quadraticCurveTo(side * 1.4, -7.2, side * 3.6, -7.8);
  ctx.quadraticCurveTo(side * 5.4, -1.8, side * 3.5, 3.6);
  ctx.closePath();
  const pinkGrad = ctx.createLinearGradient(0, -8, 0, 3);
  pinkGrad.addColorStop(0, PALETTE.earInnerDeep);
  pinkGrad.addColorStop(1, PALETTE.earInner);
  ctx.fillStyle = pinkGrad;
  ctx.fill();

  // Cream ear-furnishing fluff at the base
  ctx.beginPath();
  ctx.moveTo(-side * 2.2, 2.6);
  ctx.quadraticCurveTo(side * 1.0, -0.5, side * 3.2, 2.8);
  ctx.strokeStyle = PALETTE.cream;
  ctx.lineWidth = 1.8;
  ctx.lineCap = "round";
  ctx.stroke();

  ctx.restore();
}

/**
 * Draws one expressive Live2D jewel eye (or happy ^ arc / sleeping lid).
 * @param {number} x
 * @param {number} y
 * @param {number} scaleX
 */
function drawJewelEye(x, y, scaleX) {
  ctx.save();
  ctx.translate(x, y);
  ctx.scale(scaleX, 1);

  const open = pose.eyeOpen;
  const happy = pose.eyeHappy;

  // When happy/grooming/petted or closed for sleep, draw curved Live2D eyelid arc
  if (open < 0.22 || happy > 0.65) {
    ctx.beginPath();
    if (happy > 0.45) {
      // Happy upward ^ arc
      ctx.moveTo(-3.8, 0.8);
      ctx.quadraticCurveTo(0, -3.2, 3.8, 0.8);
    } else {
      // Peaceful sleeping downward arc
      ctx.moveTo(-3.8, -0.4);
      ctx.quadraticCurveTo(0, 2.2, 3.8, -0.4);
    }
    ctx.strokeStyle = PALETTE.mouth;
    ctx.lineWidth = 1.8;
    ctx.lineCap = "round";
    ctx.stroke();
    ctx.restore();
    return;
  }

  const rx = 3.8;
  const ry = Math.max(0.6, 4.1 * Math.min(1.25, open));

  // Clip to eye socket
  ctx.beginPath();
  ctx.ellipse(0, 0, rx, ry, 0, 0, Math.PI * 2);
  ctx.save();
  ctx.clip();

  // Sclera / outer iris base
  const irisGrad = ctx.createLinearGradient(0, -ry, 0, ry);
  irisGrad.addColorStop(0, PALETTE.eyeBase);
  irisGrad.addColorStop(0.45, PALETTE.eyeIrisUpper);
  irisGrad.addColorStop(1, PALETTE.eyeIrisLower);
  ctx.fillStyle = irisGrad;
  ctx.fillRect(-rx - 1, -ry - 1, (rx + 1) * 2, (ry + 1) * 2);

  // Gaze-shifted vertical cat pupil
  const px = pose.pupilX * 1.4;
  const py = pose.pupilY * 1.1;
  ctx.beginPath();
  ctx.ellipse(
    px,
    py,
    1.75 * pose.pupilSize,
    2.85 * Math.min(1.15, pose.pupilSize),
    0,
    0,
    Math.PI * 2
  );
  ctx.fillStyle = PALETTE.pupil;
  ctx.fill();

  // Lower luminescent iris crescent
  ctx.beginPath();
  ctx.arc(px, py + 1.5, 2.1, 0.15 * Math.PI, 0.85 * Math.PI);
  ctx.strokeStyle = "rgba(166, 255, 242, 0.65)";
  ctx.lineWidth = 1.0;
  ctx.stroke();

  // Dual 3D specular catchlights (Live2D signature eye sparkle)
  ctx.fillStyle = "#ffffff";
  ctx.beginPath();
  ctx.arc(-1.25 + px * 0.35, -1.35 + py * 0.35, 1.25, 0, Math.PI * 2);
  ctx.fill();

  ctx.beginPath();
  ctx.arc(1.35 + px * 0.2, 1.15 + py * 0.2, 0.65, 0, Math.PI * 2);
  ctx.fill();

  ctx.restore();

  // Upper lash line
  ctx.beginPath();
  ctx.ellipse(0, 0, rx, ry, 0, Math.PI * 1.08, Math.PI * 1.92);
  ctx.strokeStyle = PALETTE.pupil;
  ctx.lineWidth = 1.45;
  ctx.lineCap = "round";
  ctx.stroke();

  ctx.restore();
}

/**
 * Draws the 3D parallax head, ears, fluffy cheeks, tabby markings, jewel eyes, nose,
 * mouth, whiskers, and the animated grooming paw when cleaning fur.
 * @param {number} cx
 * @param {number} cy
 * @param {number} tSec
 * @param {number} breath
 */
function drawHeadAndFace(cx, cy, tSec, breath) {
  const loco = pose.locoBlend;
  const nap = pose.napBlend;
  const run = pose.runBlend;
  const facing = pose.facing >= 0 ? 1 : -1;

  // Head position shifts forward when walking/running and tucks down when napping
  const headBob =
    loco *
    (run > 0.3
      ? Math.sin(pose.stridePhase - 0.5) * 2.2
      : Math.sin(pose.stridePhase * 2) * 1.1);

  const hx = cx + facing * loco * (9.5 + run * 2.5);
  const hy = cy - 4.0 + nap * 10.5 + loco * 2.0 + headBob - breath * 0.6;

  const yaw = pose.headYaw;
  const pitch = pose.headPitch;

  ctx.save();
  ctx.translate(hx, hy);
  ctx.rotate(pose.headRoll);

  // 1. Ears (with 3D yaw parallax)
  drawCatEar(-1, yaw, pose.earLeftPerk);
  drawCatEar(1, yaw, pose.earRightPerk);

  // 2. 3D Volumetric Head Spheroid + Fluffy Cheek Tufts
  const headW = 15.2;
  const headH = 13.0;
  ctx.beginPath();
  ctx.moveTo(0, -headH);
  // Right crown to fluffy right cheek
  ctx.bezierCurveTo(headW * 0.85, -headH, headW * 1.12, -2, headW * 1.06, 3.5);
  // Right cheek tuft to chin
  ctx.bezierCurveTo(headW * 0.95, headH * 0.88, 6, headH * 0.96, 0, headH * 0.96);
  // Chin to left cheek tuft
  ctx.bezierCurveTo(-6, headH * 0.96, -headW * 0.95, headH * 0.88, -headW * 1.06, 3.5);
  // Left cheek to crown
  ctx.bezierCurveTo(-headW * 1.12, -2, -headW * 0.85, -headH, 0, -headH);
  ctx.closePath();

  const headGrad = ctx.createRadialGradient(
    -4 + yaw * 3,
    -5 + pitch * 2,
    2,
    0,
    0,
    headW * 1.25
  );
  headGrad.addColorStop(0, PALETTE.coatLight);
  headGrad.addColorStop(0.52, PALETTE.coatMid);
  headGrad.addColorStop(0.86, PALETTE.coatWarm);
  headGrad.addColorStop(1, PALETTE.coatDeep);
  ctx.fillStyle = headGrad;
  ctx.fill();
  ctx.lineWidth = 1.35;
  ctx.strokeStyle = PALETTE.outline;
  ctx.stroke();

  // 3. Forehead caramel tabby "M" / trio stripes (shifted by 3D yaw/pitch)
  const fx = yaw * 4.5;
  const fy = pitch * 3.0;
  ctx.fillStyle = PALETTE.stripe;
  ctx.globalAlpha = 0.65 * bodyAlpha;
  ctx.beginPath();
  ctx.ellipse(fx * 0.7, -9.2 + fy * 0.5, 1.3, 3.2, 0, 0, Math.PI * 2);
  ctx.ellipse(fx * 0.7 - 3.6, -8.4 + fy * 0.5, 1.1, 2.5, -0.28, 0, Math.PI * 2);
  ctx.ellipse(fx * 0.7 + 3.6, -8.4 + fy * 0.5, 1.1, 2.5, 0.28, 0, Math.PI * 2);
  ctx.fill();
  ctx.globalAlpha = bodyAlpha;

  // 4. Creamy muzzle mask on lower face
  ctx.beginPath();
  ctx.ellipse(fx * 0.85, 3.6 + fy * 0.7, 9.2, 6.2, 0, 0, Math.PI * 2);
  const muzzleGrad = ctx.createRadialGradient(fx, 2 + fy, 1, fx, 4 + fy, 9.5);
  muzzleGrad.addColorStop(0, "#ffffff");
  muzzleGrad.addColorStop(1, PALETTE.cream);
  ctx.fillStyle = muzzleGrad;
  ctx.fill();

  // 5. Warm rosy cheek blushes
  ctx.fillStyle = PALETTE.blush;
  ctx.beginPath();
  ctx.ellipse(-8.2 + fx * 0.75, 3.6 + fy * 0.7, 3.1, 1.8, 0, 0, Math.PI * 2);
  ctx.ellipse(8.2 + fx * 0.75, 3.6 + fy * 0.7, 3.1, 1.8, 0, 0, Math.PI * 2);
  ctx.fill();

  // 6. Left & Right Live2D Jewel Eyes with 3D perspective foreshortening
  const leftScaleX = Math.max(0.72, 1.0 - Math.max(0, yaw) * 0.24);
  const rightScaleX = Math.max(0.72, 1.0 + Math.min(0, yaw) * 0.24);
  drawJewelEye(-5.8 + fx * 0.82, 0.2 + fy * 0.75, leftScaleX);
  drawJewelEye(5.8 + fx * 0.82, 0.2 + fy * 0.75, rightScaleX);

  // 7. Cute pink triangle nose + cat ω mouth (+ tiny pink tongue during grooming!)
  const nx = fx * 1.05;
  const ny = 3.2 + fy * 0.9;
  ctx.beginPath();
  ctx.moveTo(nx - 1.7, ny - 0.8);
  ctx.lineTo(nx + 1.7, ny - 0.8);
  ctx.lineTo(nx, ny + 1.1);
  ctx.closePath();
  ctx.fillStyle = PALETTE.nose;
  ctx.fill();

  // Tiny pink tongue blep when grooming paw passes the mouth
  if (pose.groomBlend > 0.35) {
    const lickWave = Math.max(0, Math.sin(tSec * 6.8));
    if (lickWave > 0.25) {
      ctx.beginPath();
      ctx.ellipse(nx + 0.8, ny + 2.5, 1.5, 1.8 * lickWave, 0.15, 0, Math.PI * 2);
      ctx.fillStyle = "#ff7898";
      ctx.fill();
    }
  }

  // Cat ω mouth
  ctx.beginPath();
  ctx.moveTo(nx - 3.2, ny + 1.9);
  ctx.quadraticCurveTo(nx - 1.5, ny + 3.4, nx, ny + 1.6);
  ctx.quadraticCurveTo(nx + 1.5, ny + 3.4, nx + 3.2, ny + 1.9);
  ctx.strokeStyle = PALETTE.mouth;
  ctx.lineWidth = 1.25;
  ctx.lineCap = "round";
  ctx.stroke();

  // 8. Delicate whiskers on both cheeks (with subtle twitch)
  const whiskerTwitch = Math.sin(tSec * 5.2) * 0.6;
  ctx.strokeStyle = "rgba(115, 58, 38, 0.55)";
  ctx.lineWidth = 0.95;
  for (const side of [-1, 1]) {
    const wx = side * 9.5 + fx * 0.65;
    const wy = 3.2 + fy * 0.65;
    ctx.beginPath();
    ctx.moveTo(wx, wy - 1.0);
    ctx.lineTo(wx + side * 6.8, wy - 2.4 + whiskerTwitch);
    ctx.moveTo(wx, wy + 0.8);
    ctx.lineTo(wx + side * 7.2, wy + 1.1 - whiskerTwitch);
    ctx.stroke();
  }

  // 9. Animated Fur-Cleaning (Grooming) Paw rubbing cheek & ear!
  if (pose.groomBlend > 0.08) {
    ctx.save();
    ctx.globalAlpha = Math.min(1, pose.groomBlend * 1.15) * bodyAlpha;
    const lickPhase = tSec * 6.8;
    // Elliptical trajectory from mouth up over cheek toward right ear and back
    const pawX = 6.8 + Math.cos(lickPhase) * 3.2;
    const pawY = 1.5 - Math.sin(lickPhase) * 5.8;

    // Forearm from shoulder to paw
    ctx.beginPath();
    ctx.moveTo(7.5, 11.5);
    ctx.quadraticCurveTo(12.2, 7.5, pawX, pawY);
    ctx.lineCap = "round";
    ctx.strokeStyle = PALETTE.outline;
    ctx.lineWidth = 6.6;
    ctx.stroke();

    ctx.strokeStyle = PALETTE.coatMid;
    ctx.lineWidth = 4.8;
    ctx.stroke();

    // Soft white washing paw + pink pad
    ctx.beginPath();
    ctx.ellipse(pawX, pawY, 3.6, 2.9, -0.35, 0, Math.PI * 2);
    ctx.fillStyle = PALETTE.cream;
    ctx.fill();
    ctx.lineWidth = 1.15;
    ctx.strokeStyle = PALETTE.outline;
    ctx.stroke();

    ctx.beginPath();
    ctx.arc(pawX - 0.6, pawY + 0.3, 1.3, 0, Math.PI * 2);
    ctx.fillStyle = PALETTE.earInner;
    ctx.fill();
    ctx.restore();
  }

  ctx.restore();
}

/**
 * Draws floating Zzz sleep bubbles, purr hearts, and running paw dust puffs.
 */
function drawParticles() {
  for (const p of particles) {
    const progress = p.life / p.maxLife;
    const alpha = Math.sin(progress * Math.PI);
    ctx.save();
    ctx.globalAlpha = Math.max(0, Math.min(1, alpha));

    if (p.kind === "zzz") {
      const scale = 0.75 + progress * 0.45;
      ctx.translate(p.x, p.y);
      ctx.scale(scale, scale);
      ctx.font = "700 10px -apple-system, BlinkMacSystemFont, sans-serif";
      ctx.fillStyle = "#5b9bd5";
      ctx.strokeStyle = "rgba(255, 255, 255, 0.92)";
      ctx.lineWidth = 2.4;
      ctx.strokeText(p.label || "z", 0, 0);
      ctx.fillText(p.label || "z", 0, 0);
    } else if (p.kind === "heart") {
      ctx.translate(p.x, p.y);
      const s = 0.7 + progress * 0.35;
      ctx.scale(s, s);
      ctx.fillStyle = "#ff6b93";
      ctx.beginPath();
      ctx.moveTo(0, 2.2);
      ctx.bezierCurveTo(-3.5, -0.5, -3.8, -3.5, -1.6, -3.5);
      ctx.bezierCurveTo(-0.4, -3.5, 0, -2.2, 0, -1.8);
      ctx.bezierCurveTo(0, -2.2, 0.4, -3.5, 1.6, -3.5);
      ctx.bezierCurveTo(3.8, -3.5, 3.5, -0.5, 0, 2.2);
      ctx.fill();
    } else if (p.kind === "dust") {
      const r = 1.6 + progress * 2.6;
      ctx.beginPath();
      ctx.arc(p.x, p.y, r, 0, Math.PI * 2);
      ctx.fillStyle = "rgba(235, 220, 200, 0.68)";
      ctx.fill();
    } else if (p.kind === "spark") {
      const s = 1.6 + progress * 2.4;
      ctx.translate(p.x, p.y);
      ctx.rotate(Math.PI / 4);
      ctx.fillStyle = "rgba(255, 214, 130, 0.96)";
      ctx.fillRect(-s / 2, -s / 2, s, s);
      ctx.fillStyle = "rgba(255, 250, 235, 0.92)";
      ctx.fillRect(-s / 5, -s / 5, s / 2.5, s / 2.5);
    } else if (p.kind === "ring") {
      const r = 4 + progress * 18;
      ctx.beginPath();
      ctx.ellipse(p.x, p.y, r, r * 0.38, 0, 0, Math.PI * 2);
      ctx.strokeStyle = "rgba(255, 214, 130, 0.9)";
      ctx.lineWidth = 1.6;
      ctx.stroke();
    }
    ctx.restore();
  }
}

/**
 * Renders one complete 60fps frame of the 3D/Live2D cat companion.
 * @param {number} tSec
 */
function drawCatFrame(tSec) {
  syncCanvasResolution();
  ctx.save();
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, LOGICAL_SIZE, LOGICAL_SIZE);

  // Cross-display teleport: a squash-and-shrink departure and an overshoot pop-in. Reduced
  // motion keeps a simple fade so the cat never disappears without a cue.
  const tpOut = pose.tpOutT || 0;
  const tpIn = pose.tpInT || 0;
  let tpScale = 1;
  let tpAlpha = 1;
  let tpLift = 0;
  let tpSquashX = 1;
  let tpSquashY = 1;
  // The fade finishes ahead of the Rust swap deadline. Rust moves the window on its own clock
  // at TELEPORT_OUT_MS, so waiting for the full phase would let IPC/render latency move a
  // partly visible cat: reach zero at ~120 ms (normal) or the first reduced-motion frame.
  const fadeOut = Math.min(1, tpOut * (reduceMotion ? 2 : 1.5));
  if (reduceMotion) {
    if (tpOut > 0) {
      tpAlpha = 1 - fadeOut;
    }
    if (tpIn > 0) {
      tpAlpha = Math.min(1, tpIn * 4);
    }
  } else if (tpOut > 0) {
    const ease = easeInCubic(tpOut);
    tpScale = 1 - 0.5 * ease;
    tpAlpha = 1 - fadeOut;
    tpSquashX = 1 + 0.18 * tpOut;
    tpSquashY = 1 - 0.3 * tpOut;
  } else if (tpIn > 0) {
    const ease = easeOutBack(tpIn);
    tpScale = 0.5 + 0.5 * ease;
    tpAlpha = Math.min(1, tpIn * 4);
    const overshoot = Math.sin(tpIn * Math.PI) * 0.08;
    tpSquashX = 1 + overshoot;
    tpSquashY = 1 - overshoot;
    tpLift = Math.sin(tpIn * Math.PI) * 3.5;
  }
  if (tpOut > 0 || tpIn > 0) {
    // Remember the last teleport frame so a cancel can ramp back from where the cat was.
    lastTpAlpha = Math.max(0, Math.min(1, tpAlpha));
    lastTpScale = tpScale;
  }
  const cancelT = Math.min(1, Math.max(0, (tSec - cancelAtSec) / 0.12));
  const cancelRamp = cancelAtSec > -Infinity && cancelT < 1;
  if (cancelRamp) {
    const eased = 1 - (1 - cancelT) * (1 - cancelT);
    tpAlpha = lerp(cancelFromAlpha, 1, eased);
    tpScale = lerp(cancelFromScale, 1, eased);
    tpLift = 0;
    tpSquashX = 1;
    tpSquashY = 1;
  }

  // The fade and the particle burst need different scopes: per-layer alpha assignments below
  // multiply `bodyAlpha`, while particles are drawn after this transform is restored so they
  // are not squashed by the departure shrink.
  ctx.save();
  bodyAlpha = 1;
  if (tpOut > 0 || tpIn > 0 || cancelRamp) {
    bodyAlpha = Math.max(0, Math.min(1, tpAlpha));
    ctx.globalAlpha = bodyAlpha;
    ctx.translate(36, 60);
    ctx.scale(tpScale * tpSquashX, tpScale * tpSquashY);
    ctx.translate(-36, -60 - tpLift);
  }

  // Breathing wave (slower and deeper when napping)
  const breathFreq = lerp(2.7, 1.4, pose.napBlend);
  const breath = Math.sin(tSec * breathFreq);

  // Startled hop offset when alert
  const alertHop = pose.alertBlend * Math.abs(Math.sin(tSec * 12.0)) * 5.0;
  const cx = 36;
  const cy = 36 - alertHop;

  // 1. Soft 3D ground contact shadow
  const shadowRx = lerp(lerp(15.5, 18.5, pose.napBlend), 17.5 + pose.runBlend * 2.5, pose.locoBlend);
  const shadowRy = 4.2;
  ctx.beginPath();
  ctx.ellipse(cx, 60.5, shadowRx, shadowRy, 0, 0, Math.PI * 2);
  const shadowGrad = ctx.createRadialGradient(cx, 60.5, 2, cx, 60.5, shadowRx);
  shadowGrad.addColorStop(0, "rgba(35, 20, 10, 0.34)");
  shadowGrad.addColorStop(1, "rgba(35, 20, 10, 0.0)");
  ctx.fillStyle = shadowGrad;
  ctx.fill();

  // 2. Torso, tail, quadruped walking/running legs, and seated paws
  drawTorsoAndPaws(cx, cy, breath);

  // 3. 3D Parallax Head, ears, jewel eyes, whiskers, and fur-cleaning paw
  drawHeadAndFace(cx, cy, tSec, breath);

  // 4. Alert exclamation mark badge
  if (pose.alertBlend > 0.25) {
    ctx.save();
    ctx.globalAlpha = Math.min(1, pose.alertBlend * 1.2) * bodyAlpha;
    ctx.font = "800 13px -apple-system, BlinkMacSystemFont, sans-serif";
    ctx.fillStyle = "#ff9f0a";
    ctx.strokeStyle = "#ffffff";
    ctx.lineWidth = 2.5;
    ctx.strokeText("!", cx + 16, 15);
    ctx.fillText("!", cx + 16, 15);
    ctx.restore();
  }

  // End of the teleport body scope: particles keep their own alpha and are not scaled.
  ctx.restore();
  bodyAlpha = 1;

  // 5. Floating Zzz, purr hearts, and running dust puffs
  drawParticles();

  ctx.restore();
}

// Dual 60fps driver: uses requestAnimationFrame when active and a 16ms fallback timer so
// macOS WKWebView never throttles the cat's animations on a non-activating window, while
// pausing cleanly (0 GPU/CPU cost) when hidden.
let lastFrameMs = performance.now();
// Reduced motion keeps the cat alive but at a calm, low frame rate instead of 60fps.
const reduceMotionQuery = window.matchMedia("(prefers-reduced-motion: reduce)");
let reduceMotion = reduceMotionQuery.matches;
reduceMotionQuery.addEventListener("change", (e) => {
  reduceMotion = e.matches;
});
/** @type {number | null} */
let timerId = null;
/** @type {number | null} */
let rafId = null;

function isPaused() {
  return document.visibilityState === "hidden";
}

function tickFrame() {
  if (isPaused()) {
    return;
  }
  const nowMs = performance.now();
  const elapsedMs = nowMs - lastFrameMs;
  if (elapsedMs < (reduceMotion ? 90 : 8)) {
    return;
  }
  const dt = Math.min(0.05, elapsedMs / 1000);
  lastFrameMs = nowMs;
  const tSec = nowMs / 1000;
  stepSimulation(tSec, dt);
  drawCatFrame(tSec);
}

function rafLoop() {
  if (isPaused()) {
    rafId = null;
    return;
  }
  tickFrame();
  rafId = requestAnimationFrame(rafLoop);
}

function syncLoopState() {
  if (isPaused()) {
    if (timerId !== null) {
      clearInterval(timerId);
      timerId = null;
    }
    if (rafId !== null) {
      cancelAnimationFrame(rafId);
      rafId = null;
    }
    return;
  }
  lastFrameMs = performance.now();
  if (timerId === null) {
    timerId = setInterval(tickFrame, 16);
  }
  if (rafId === null) {
    rafId = requestAnimationFrame(rafLoop);
  }
}

document.addEventListener("visibilitychange", syncLoopState);
listen("avatar-state", (/** @type {{ payload: AvatarView }} */ e) => renderState(e.payload));
invoke("avatar_state").then((state) => {
  renderState(state);
  syncLoopState();
});
syncLoopState();
