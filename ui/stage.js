// Aperture M4 Director Stage: Auto-Discovered Deliverables, Video/Image Red-Pen Canvas, & Diff Pinning
(() => {
  const FRAME_STEP_SECS = 1 / 30;
  const $ = (id) => document.getElementById(id);
  const el = (tag, cls, txt) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (txt !== undefined) n.textContent = txt;
    return n;
  };

  const KIND_ICONS = {
    video: '<rect x="1.8" y="3" width="12.4" height="10" rx="1.5"/><polygon points="6.6,5.6 10.6,8 6.6,10.4"/>',
    image: '<rect x="2" y="2.5" width="12" height="11" rx="1.5"/><circle cx="5.5" cy="6" r="1.1"/><path d="M2.5 11.8l3.3-3.2 2.5 2.4 2-1.8 3.2 2.6"/>',
    audio: '<path d="M2.5 8h1.8l1.7-4 2.2 8 2-5.5 1.5 1.5h1.8"/>',
    html: '<polyline points="5.2,5.2 2.3,8 5.2,10.8"/><polyline points="10.8,5.2 13.7,8 10.8,10.8"/><line x1="9.2" y1="3.5" x2="6.8" y2="12.5"/>',
    document: '<path d="M3.5 2.2h6.5l2.5 2.5v9.1H3.5z"/><line x1="5.5" y1="7.5" x2="10.5" y2="7.5"/><line x1="5.5" y1="10.2" x2="9.2" y2="10.2"/>',
  };

  const makeSvg = (kind) => {
    const s = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    s.setAttribute("viewBox", "0 0 16 16");
    s.setAttribute("class", "ico");
    s.innerHTML = KIND_ICONS[kind] || KIND_ICONS.document;
    return s;
  };

  const formatBytes = (n) => {
    if (!Number.isFinite(n) || n < 1024) return `${n || 0} B`;
    return n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(2)} MB`;
  };

  const formatTimeMs = (ms) => {
    const total = Math.max(0, Math.round(ms || 0));
    const mins = Math.floor(total / 60000);
    const secs = Math.floor((total % 60000) / 1000);
    return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}.${String(total % 1000).padStart(3, "0")}`;
  };

  const ST = {
    ctx: null, deliverables: [], annotations: [], selectedKey: null,
    selectedItem: null, mediaEl: null, canvasEl: null, regionBp: null, diffPin: null,
  };
  const itemKey = (d) => `${d.member}::${d.rel_path}`;
  const setBadge = (id, n) => { const b = $(id); if (b) { b.hidden = !(n > 0); b.textContent = String(n || 0); } };

  async function loadDeliverables() {
    const sid = ST.ctx && ST.ctx.getSessionId();
    if (!sid) { ST.deliverables = []; setBadge("badgeStage", 0); return; }
    try {
      const res = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/deliverables`);
      ST.deliverables = res.deliverables || [];
      setBadge("badgeStage", ST.deliverables.length);
      renderDeliverableList();
    } catch (e) {
      setBadge("badgeStage", 0);
      $("deliverableList").innerHTML = "";
      $("deliverableList").appendChild(el("div", "hint mono", `Stage scan unavailable: ${e.message}`));
    }
  }

  function renderDeliverableList() {
    const box = $("deliverableList");
    box.innerHTML = "";
    const filter = $("stageMemberFilter").value;
    const list = filter ? ST.deliverables.filter((d) => d.member === filter) : ST.deliverables;

    if (!list.length) {
      box.appendChild(el("div", "card event", "Zero deliverables on disk yet. Generated videos, images, audio, HTML, and output docs auto-appear here."));
      if (!ST.deliverables.length) {
        $("stageMonitorBox").hidden = true;
        ST.selectedItem = null;
        ST.selectedKey = null;
      }
      return;
    }

    for (const d of list) {
      const key = itemKey(d);
      const btn = el("button", "deliv-item" + (key === ST.selectedKey ? " active" : ""));
      const meta = el("div", "flex-1"), top = el("div", "row-between");
      top.append(el("span", "mono ellipsis", d.rel_path), el("span", "badge", `@${d.member}`));
      meta.append(top, el("div", "hint mono", `${d.kind} · ${d.workspace_mode} · ${formatBytes(d.size_bytes)}`));
      btn.append(makeSvg(d.kind), meta);
      btn.onclick = () => selectDeliverable(d, true);
      box.appendChild(btn);
    }

    const active = list.find((d) => itemKey(d) === ST.selectedKey) || list[0];
    if (active) {
      const changed = !ST.selectedItem || itemKey(active) !== ST.selectedKey ||
        active.modified_epoch_secs !== ST.selectedItem.modified_epoch_secs ||
        active.size_bytes !== ST.selectedItem.size_bytes;
      if (changed) selectDeliverable(active, true);
    }
  }

  function selectDeliverable(item, forceReload) {
    const sid = ST.ctx && ST.ctx.getSessionId();
    if (!sid || !item) return;
    const key = itemKey(item);
    if (!forceReload && ST.selectedKey === key && ST.mediaEl) return;

    ST.selectedKey = key;
    ST.selectedItem = item;
    ST.regionBp = null;
    ST.mediaEl = null;
    ST.canvasEl = null;
    $("btnClearRegion").hidden = true;
    $("stageMonitorBox").hidden = false;
    $("monitorTitle").textContent = `@${item.member} · ${item.rel_path}`;
    $("monitorMeta").textContent = `${item.kind.toUpperCase()} · ${formatBytes(item.size_bytes)}`;

    const filter = $("stageMemberFilter").value;
    const visible = filter ? ST.deliverables.filter((d) => d.member === filter) : ST.deliverables;
    document.querySelectorAll(".deliv-item").forEach((n, i) => n.classList.toggle("active", visible[i] && itemKey(visible[i]) === key));

    const vp = $("monitorViewport"), tp = $("monitorTransport");
    vp.innerHTML = "";
    tp.innerHTML = "";
    tp.hidden = true;

    const url = `/api/sessions/${encodeURIComponent(sid)}/file?member=${encodeURIComponent(item.member)}&path=${encodeURIComponent(item.rel_path)}&v=${item.modified_epoch_secs || 0}`;

    if (item.kind === "video") {
      const wrap = el("div", "media-frame"), vid = document.createElement("video"), cvs = el("canvas", "redpen-canvas");
      vid.src = url;
      vid.preload = "metadata";
      vid.playsInline = true;
      wrap.append(vid, cvs);
      vp.appendChild(wrap);
      ST.mediaEl = vid;
      ST.canvasEl = cvs;
      buildVideoTransport(vid, tp);
      attachRedPenCanvas(cvs, vid);
    } else if (item.kind === "image") {
      const wrap = el("div", "media-frame"), img = document.createElement("img"), cvs = el("canvas", "redpen-canvas");
      img.src = url;
      img.alt = item.rel_path;
      img.onload = () => redrawOverlay();
      wrap.append(img, cvs);
      vp.appendChild(wrap);
      ST.mediaEl = img;
      ST.canvasEl = cvs;
      attachRedPenCanvas(cvs, img);
    } else if (item.kind === "audio") {
      const aud = document.createElement("audio");
      aud.controls = true;
      aud.preload = "metadata";
      aud.src = url;
      aud.style.width = "100%";
      vp.appendChild(aud);
      ST.mediaEl = aud;
      buildAudioTransport(aud, tp);
    } else if (item.kind === "html") {
      const ifr = el("iframe", "stage-iframe");
      ifr.setAttribute("sandbox", "allow-scripts");
      ifr.src = url;
      vp.appendChild(ifr);
      tp.hidden = false;
      const btnReload = el("button", "mini-btn", "Reload HTML");
      btnReload.onclick = () => { ifr.src = `${url}&r=${Date.now()}`; };
      tp.append(el("span", "hint mono", "Sandboxed live preview (allow-scripts)"), btnReload);
    } else if ((item.mime_type || "").includes("pdf") || item.rel_path.toLowerCase().endsWith(".pdf")) {
      const ifr = el("iframe", "stage-iframe");
      ifr.src = url;
      vp.appendChild(ifr);
    } else {
      const pre = el("pre", "mono-pre", "Loading document...");
      pre.style.width = "100%";
      pre.style.maxHeight = "250px";
      vp.appendChild(pre);
      fetch(url).then((r) => r.text()).then((t) => { pre.textContent = t; }).catch((e) => { pre.textContent = e.message; });
    }
    updateRedPenPinText();
  }

  function buildVideoTransport(vid, tp) {
    tp.hidden = false;
    const btnPlay = el("button", "mini-btn", "Play");
    const btnPrev = el("button", "mini-btn", "-1f");
    const btnNext = el("button", "mini-btn", "+1f");
    const scrub = Object.assign(document.createElement("input"), { type: "range", min: "0", max: "1000", value: "0" });
    const tc = el("span", "badge mono", "00:00.000 · F0");

    const syncUi = () => {
      const cur = vid.currentTime || 0, dur = vid.duration || 0;
      btnPlay.textContent = vid.paused ? "Play" : "Pause";
      tc.textContent = `${formatTimeMs(cur * 1000)} · F${Math.round(cur * 30)}`;
      if (dur > 0) scrub.value = String(Math.round((cur / dur) * 1000));
      updateRedPenPinText();
    };
    btnPlay.onclick = () => (vid.paused ? vid.play() : vid.pause());
    btnPrev.onclick = () => { vid.pause(); vid.currentTime = Math.max(0, (vid.currentTime || 0) - FRAME_STEP_SECS); };
    btnNext.onclick = () => { vid.pause(); vid.currentTime = Math.min(vid.duration || 1e9, (vid.currentTime || 0) + FRAME_STEP_SECS); };
    scrub.oninput = () => {
      vid.pause();
      if (vid.duration > 0) vid.currentTime = (Number(scrub.value) / 1000) * vid.duration;
    };
    ["loadedmetadata", "timeupdate", "play", "pause", "seeked"].forEach((ev) => vid.addEventListener(ev, syncUi));
    vid.addEventListener("loadeddata", redrawOverlay);
    tp.append(btnPlay, btnPrev, btnNext, scrub, tc);
  }

  function buildAudioTransport(aud, tp) {
    tp.hidden = false;
    const btnBack = el("button", "mini-btn", "-1s"), btnFwd = el("button", "mini-btn", "+1s");
    const tc = el("span", "badge mono ml-auto", "00:00.000");
    const sync = () => { tc.textContent = formatTimeMs((aud.currentTime || 0) * 1000); updateRedPenPinText(); };
    btnBack.onclick = () => { aud.currentTime = Math.max(0, (aud.currentTime || 0) - 1); };
    btnFwd.onclick = () => { aud.currentTime = Math.min(aud.duration || 1e9, (aud.currentTime || 0) + 1); };
    ["timeupdate", "seeked", "loadedmetadata"].forEach((ev) => aud.addEventListener(ev, sync));
    tp.append(btnBack, btnFwd, tc);
  }

  function attachRedPenCanvas(canvas, mediaEl) {
    let dragStart = null;
    const toLocal = (e) => {
      const r = canvas.getBoundingClientRect();
      return { w: r.width, h: r.height, x: Math.max(0, Math.min(r.width, e.clientX - r.left)), y: Math.max(0, Math.min(r.height, e.clientY - r.top)) };
    };
    const calcBp = (a, b, w, h) => {
      if (w <= 0 || h <= 0) return null;
      const x0 = Math.min(a.x, b.x), y0 = Math.min(a.y, b.y), bw = Math.abs(b.x - a.x), bh = Math.abs(b.y - a.y);
      if (bw < 4 || bh < 4) return null;
      const x_bp = Math.min(10000, Math.max(0, Math.round((x0 / w) * 10000)));
      const y_bp = Math.min(10000, Math.max(0, Math.round((y0 / h) * 10000)));
      return {
        x_bp, y_bp,
        w_bp: Math.min(10000 - x_bp, Math.max(1, Math.round((bw / w) * 10000))),
        h_bp: Math.min(10000 - y_bp, Math.max(1, Math.round((bh / h) * 10000))),
      };
    };

    canvas.addEventListener("pointerdown", (e) => {
      if (mediaEl.tagName === "VIDEO" && !mediaEl.paused) mediaEl.pause();
      canvas.setPointerCapture(e.pointerId);
      dragStart = toLocal(e);
    });
    canvas.addEventListener("pointermove", (e) => {
      if (!dragStart) return;
      const cur = toLocal(e);
      ST.regionBp = calcBp(dragStart, cur, cur.w, cur.h);
      redrawOverlay();
      updateRedPenPinText();
    });
    canvas.addEventListener("pointerup", (e) => {
      if (!dragStart) return;
      const cur = toLocal(e);
      ST.regionBp = calcBp(dragStart, cur, cur.w, cur.h);
      dragStart = null;
      $("btnClearRegion").hidden = !ST.regionBp;
      redrawOverlay();
      updateRedPenPinText();
      if (ST.regionBp) $("redpenNote").focus();
    });
  }

  function drawRedPenBoxOnContext(ctx, w, h, bp) {
    if (!bp || w <= 0 || h <= 0) return;
    const x = (bp.x_bp / 10000) * w, y = (bp.y_bp / 10000) * h;
    const bw = (bp.w_bp / 10000) * w, bh = (bp.h_bp / 10000) * h;
    ctx.fillStyle = "rgba(224, 72, 62, 0.16)";
    ctx.fillRect(x, y, bw, bh);
    ctx.strokeStyle = "#E0483E";
    ctx.lineWidth = 2;
    ctx.strokeRect(x, y, bw, bh);

    const t = Math.min(10, bw * 0.25, bh * 0.25);
    ctx.strokeStyle = "#E59A38";
    ctx.lineWidth = 2.2;
    ctx.beginPath();
    ctx.moveTo(x, y + t); ctx.lineTo(x, y); ctx.lineTo(x + t, y);
    ctx.moveTo(x + bw - t, y); ctx.lineTo(x + bw, y); ctx.lineTo(x + bw, y + t);
    ctx.moveTo(x, y + bh - t); ctx.lineTo(x, y + bh); ctx.lineTo(x + t, y + bh);
    ctx.moveTo(x + bw - t, y + bh); ctx.lineTo(x + bw, y + bh); ctx.lineTo(x + bw, y + bh - t);
    ctx.stroke();
  }

  function redrawOverlay() {
    const cvs = ST.canvasEl;
    if (!cvs) return;
    const r = cvs.getBoundingClientRect(), dpr = window.devicePixelRatio || 1;
    cvs.width = Math.max(1, Math.round(r.width * dpr));
    cvs.height = Math.max(1, Math.round(r.height * dpr));
    const ctx = cvs.getContext("2d");
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, r.width, r.height);
    if (ST.regionBp) drawRedPenBoxOnContext(ctx, r.width, r.height, ST.regionBp);
  }

  function captureCompositePng() {
    const m = ST.mediaEl;
    if (!m || (m.tagName !== "VIDEO" && m.tagName !== "IMG")) return null;
    const sw = m.videoWidth || m.naturalWidth || m.clientWidth || 0;
    const sh = m.videoHeight || m.naturalHeight || m.clientHeight || 0;
    if (sw <= 0 || sh <= 0) return null;
    const scale = Math.min(1, 1280 / Math.max(sw, sh));
    const cw = Math.max(1, Math.round(sw * scale)), ch = Math.max(1, Math.round(sh * scale));
    try {
      const off = Object.assign(document.createElement("canvas"), { width: cw, height: ch });
      const ctx = off.getContext("2d");
      ctx.drawImage(m, 0, 0, cw, ch);
      if (ST.regionBp) drawRedPenBoxOnContext(ctx, cw, ch, ST.regionBp);
      const url = off.toDataURL("image/png");
      return url && url.startsWith("data:image/png;base64,") && url.length > 64 ? url : null;
    } catch (_) {
      return null;
    }
  }

  function currentMediaTimeMs() {
    if (!ST.selectedItem || !ST.mediaEl) return null;
    return (ST.selectedItem.kind === "video" || ST.selectedItem.kind === "audio")
      ? Math.max(0, Math.round((ST.mediaEl.currentTime || 0) * 1000))
      : null;
  }

  function updateRedPenPinText() {
    const item = ST.selectedItem;
    if (!item) return;
    const parts = [`Target @${item.member}`];
    const ms = currentMediaTimeMs();
    if (ms !== null) parts.push(`@ ${formatTimeMs(ms)}`);
    if (ST.regionBp) {
      const b = ST.regionBp;
      parts.push(`Box ${(b.x_bp / 100).toFixed(1)}%,${(b.y_bp / 100).toFixed(1)}% (${(b.w_bp / 100).toFixed(1)}%x${(b.h_bp / 100).toFixed(1)}%)`);
    } else if (item.kind === "video" || item.kind === "image") {
      parts.push("Drag frame to box region");
    }
    $("redpenPins").textContent = parts.join(" · ");
  }

  async function submitRedPen() {
    const sid = ST.ctx && ST.ctx.getSessionId(), item = ST.selectedItem;
    const note = $("redpenNote").value.trim();
    if (!sid || !item || !note) return;
    const ov = ST.ctx.getTurnOverrides(), runTurn = $("redpenRunTurn").checked;
    const snapshot = (item.kind === "video" || item.kind === "image") ? captureCompositePng() : null;
    try {
      $("btnSendRedpen").disabled = true;
      const res = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/annotations`, {
        method: "POST",
        body: {
          member: item.member, target_path: item.rel_path, media_time_ms: currentMediaTimeMs(),
          line_number: null, region_bp: ST.regionBp, snapshot_png_base64: snapshot,
          note, run_turn: runTurn, engine: ov.engine, model: ov.model, thinking: ov.thinking,
        },
      });
      $("redpenNote").value = "";
      ST.regionBp = null;
      $("btnClearRegion").hidden = true;
      redrawOverlay();
      updateRedPenPinText();
      await loadAnnotations();
      const seq = res.annotation ? res.annotation.seq : "?";
      ST.ctx.setStatus(res.turn_started ? `Red-Pen #${seq} dispatched live turn to @${item.member}` : `Red-Pen #${seq} recorded`);
      if (res.turn_started) ST.ctx.notifyRedPenTurn(item.member, `[Red-Pen #${seq} · ${item.rel_path}] ${note}`);
    } catch (e) {
      ST.ctx.setStatus(`Red-Pen error: ${e.message}`);
    } finally {
      $("btnSendRedpen").disabled = false;
    }
  }

  async function loadAnnotations() {
    const sid = ST.ctx && ST.ctx.getSessionId();
    if (!sid) return;
    try {
      const res = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/annotations`);
      ST.annotations = (res.annotations || []).slice().reverse();
      renderAnnotations();
    } catch (_) {
      $("annotationList").innerHTML = "";
    }
  }

  function renderAnnotations() {
    const box = $("annotationList");
    box.innerHTML = "";
    if (!ST.annotations.length) {
      box.appendChild(el("div", "hint mono", "No Director Red-Pen annotations recorded yet."));
      return;
    }
    for (const a of ST.annotations) {
      const card = el("div", "ann-card"), tags = [];
      if (a.media_time_ms != null) tags.push(formatTimeMs(a.media_time_ms));
      if (a.line_number != null) tags.push(`L${a.line_number}`);
      if (a.region_bp) tags.push(`${(a.region_bp.w_bp / 100).toFixed(0)}%x${(a.region_bp.h_bp / 100).toFixed(0)}%`);
      if (a.snapshot_file) tags.push("PNG");
      const head = el("div", "card-head");
      head.append(el("span", "amber-txt", `#${a.seq} -> @${a.member} · ${a.target_path}`), el("span", "", tags.join(" · ")));
      card.append(head, el("div", "card-body", a.note));
      card.onclick = () => {
        const match = ST.deliverables.find((d) => d.member === a.member && d.rel_path === a.target_path);
        if (match) {
          selectDeliverable(match, false);
          if (a.media_time_ms != null && ST.mediaEl && "currentTime" in ST.mediaEl) ST.mediaEl.currentTime = a.media_time_ms / 1000;
        }
      };
      box.appendChild(card);
    }
  }

  function renderUnifiedDiff(diffStat, patch) {
    const box = $("diffViewer");
    box.innerHTML = "";
    ST.diffPin = null;
    $("diffPinBar").hidden = true;
    const text = ((diffStat ? diffStat + "\n\n" : "") + (patch || "(clean worktree)")).replace(/\r\n/g, "\n");
    let curFile = null, oldLn = 0, newLn = 0;

    for (const rawLine of text.split("\n")) {
      let cls = "diff-line", gutter = "", pinLine = null;
      if (rawLine.startsWith("diff --git ")) {
        cls += " hdr";
        const m = rawLine.match(/\sb\/(.+)$/);
        if (m) curFile = m[1];
      } else if (rawLine.startsWith("+++ b/")) {
        cls += " hdr";
        curFile = rawLine.slice(6).trim();
      } else if (rawLine.startsWith("--- ")) {
        cls += " hdr";
      } else if (rawLine.startsWith("@@")) {
        cls += " hunk";
        const m = rawLine.match(/@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
        if (m) { oldLn = Number(m[1]); newLn = Number(m[2]); }
      } else if (curFile && rawLine.startsWith("+")) {
        cls += " add"; gutter = String(newLn); pinLine = newLn++;
      } else if (curFile && rawLine.startsWith("-")) {
        cls += " del"; gutter = String(oldLn); pinLine = newLn || oldLn; oldLn++;
      } else if (curFile && newLn > 0) {
        gutter = String(newLn); pinLine = newLn++; oldLn++;
      }

      const row = el("div", cls);
      row.append(el("span", "diff-ln", gutter), el("span", "", rawLine));
      if (curFile && pinLine) {
        const fileRef = curFile, lineRef = pinLine;
        row.onclick = () => {
          box.querySelectorAll(".diff-line.pinned").forEach((x) => x.classList.remove("pinned"));
          row.classList.add("pinned");
          ST.diffPin = { file: fileRef, line: lineRef };
          $("diffPinLabel").textContent = `Red-Pen @${ST.ctx.getMember()} · ${fileRef}:L${lineRef}`;
          $("diffPinBar").hidden = false;
          $("diffPinNote").focus();
        };
      }
      box.appendChild(row);
    }
  }

  async function inspectDiff(dryRun) {
    const sid = ST.ctx && ST.ctx.getSessionId();
    if (!sid) return;
    const member = ST.ctx.getMember();
    const allowed_paths = $("allowedPathsInput").value.split(",").map((s) => s.trim()).filter(Boolean);
    try {
      if (dryRun) {
        const res = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/merge`, { method: "POST", body: { member, allowed_paths, dry_run: true } });
        const pf = res.preflight || {};
        $("diffMeta").textContent = `Preflight @${member}: can_apply=${pf.can_apply} · violations=${(pf.violations || []).length} · conflicts=${(pf.conflicts || []).length}`;
      } else {
        const r = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/diff?member=${encodeURIComponent(member)}`);
        const cnt = (r.changed_files || []).length;
        setBadge("badgeDiff", cnt);
        $("diffMeta").textContent = `Lease ${r.lease_id} · ${cnt} changed · can_apply=${r.preflight && r.preflight.can_apply}`;
        renderUnifiedDiff(r.diff_stat, r.patch_preview);
      }
    } catch (e) {
      setBadge("badgeDiff", 0);
      $("diffMeta").textContent = e.message;
      $("diffViewer").innerHTML = "";
    }
  }

  async function mergeToRoot() {
    const sid = ST.ctx && ST.ctx.getSessionId();
    if (!sid) return;
    const member = ST.ctx.getMember();
    const allowed_paths = $("allowedPathsInput").value.split(",").map((s) => s.trim()).filter(Boolean);
    try {
      const r = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/merge`, {
        method: "POST", body: { member, allowed_paths, release: $("releaseAfterMerge").checked },
      });
      $("diffMeta").textContent = `Merged ${(r.applied_files || []).length} file(s) to root; released=${r.released_lease}`;
      await ST.ctx.refreshDetail();
    } catch (e) {
      const pf = e.data && e.data.preflight;
      $("diffMeta").textContent = e.message + (pf ? ` (violations=${(pf.violations || []).length}, conflicts=${(pf.conflicts || []).length})` : "");
    }
  }

  async function sendDiffPin() {
    const sid = ST.ctx && ST.ctx.getSessionId(), note = $("diffPinNote").value.trim();
    if (!sid || !ST.diffPin || !note) return;
    const member = ST.ctx.getMember(), ov = ST.ctx.getTurnOverrides(), pin = ST.diffPin;
    try {
      const res = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/annotations`, {
        method: "POST",
        body: { member, target_path: pin.file, line_number: pin.line, note, run_turn: true, engine: ov.engine, model: ov.model, thinking: ov.thinking },
      });
      $("diffPinNote").value = "";
      $("diffPinBar").hidden = true;
      await loadAnnotations();
      const seq = res.annotation ? res.annotation.seq : "?";
      ST.ctx.setStatus(`Line Red-Pen #${seq} sent to @${member}`);
      if (res.turn_started) ST.ctx.notifyRedPenTurn(member, `[Red-Pen #${seq} · ${pin.file}:L${pin.line}] ${note}`);
    } catch (e) {
      ST.ctx.setStatus(`Line Red-Pen error: ${e.message}`);
    }
  }

  async function probeDiffBadge(isShare) {
    const sid = ST.ctx && ST.ctx.getSessionId();
    if (!sid || !isShare) { setBadge("badgeDiff", 0); return; }
    try {
      const r = await ST.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/diff?member=${encodeURIComponent(ST.ctx.getMember())}&max_chars=512`);
      setBadge("badgeDiff", (r.changed_files || []).length);
    } catch (_) { setBadge("badgeDiff", 0); }
  }

  function syncMemberFilter(members) {
    const sel = $("stageMemberFilter"), prev = sel.value;
    sel.innerHTML = "";
    sel.appendChild(new Option("All agents", ""));
    for (const m of members || []) sel.appendChild(new Option(`@${m.name}`, m.name));
    if ([...sel.options].some((o) => o.value === prev)) sel.value = prev;
  }

  function clearDraft() {
    ST.deliverables = []; ST.annotations = []; ST.selectedKey = null; ST.selectedItem = null;
    setBadge("badgeStage", 0); setBadge("badgeDiff", 0);
    $("stageMonitorBox").hidden = true;
    $("deliverableList").innerHTML = "";
    $("annotationList").innerHTML = "";
    $("diffViewer").innerHTML = "";
    $("diffMeta").textContent = "Start a Worktree thread to inspect isolated Git changes.";
  }

  window.ApertureStage = {
    init(ctx) {
      ST.ctx = ctx;
      $("btnRefreshStage").onclick = () => { loadDeliverables(); loadAnnotations(); };
      $("stageMemberFilter").onchange = renderDeliverableList;
      $("btnClearRegion").onclick = () => { ST.regionBp = null; $("btnClearRegion").hidden = true; redrawOverlay(); updateRedPenPinText(); };
      $("btnSendRedpen").onclick = submitRedPen;
      $("redpenNote").addEventListener("keydown", (e) => { if (!e.isComposing && (e.ctrlKey || e.metaKey || !e.shiftKey) && e.key === "Enter") { e.preventDefault(); submitRedPen(); } });
      $("btnRefreshDiff").onclick = () => inspectDiff(false);
      $("btnPreflight").onclick = () => inspectDiff(true);
      $("btnMerge").onclick = mergeToRoot;
      $("btnCancelDiffPin").onclick = () => { $("diffPinBar").hidden = true; ST.diffPin = null; };
      $("btnSendDiffPin").onclick = sendDiffPin;
      $("diffPinNote").addEventListener("keydown", (e) => { if (!e.isComposing && e.key === "Enter") sendDiffPin(); });
      window.addEventListener("resize", redrawOverlay);
    },
    refreshSession(isShare) { loadDeliverables(); loadAnnotations(); probeDiffBadge(isShare); },
    clearDraft,
    probeDiffBadge,
    inspectDiff: () => inspectDiff(false),
    syncMemberFilter,
    onSseEvent(data) { if (data.kind === "annotation_added") loadAnnotations(); },
  };
})();
