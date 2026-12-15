// Aperture T3-Benchmarked Workbench Controller: Auto-Thread on Enter, Project Tree, Live SSE & Economy
(() => {
  const S = {
    status: null, sessions: [], projects: [], activeProject: "", activeBranch: "",
    sessionId: null, detail: null, member: "main", slot: "auto", multiSlots: [],
    draftMode: "inherit", draftIncludeDirty: false, thinking: "", skill: "", model: "", fallback: "",
    pendingExtraDirs: [], inspectorPane: null, submitting: false, es: null,
    live: {}, turnMeta: {}, lastAlerts: {}, runningSessions: new Set(), cfgProfiles: [], activeSkill: null,
  };

  const $ = (id) => document.getElementById(id);
  const el = (tag, cls, txt) => { const n = document.createElement(tag); if (cls) n.className = cls; if (txt !== undefined) n.textContent = txt; return n; };
  const Pop = () => window.AperturePopovers;
  const Stage = () => window.ApertureStage;
  const liveKey = (m, sid = S.sessionId) => `${sid || ""}::${m}`;
  const metaKey = (sid, m, seq) => `${sid}::${m}::${seq}`;
  const setStatus = (msg) => { $("turnStatusText").textContent = msg || ""; };
  const baseName = (p) => String(p || "Project").replace(/[\\/]+$/, "").split(/[\\/]/).pop() || "Project";
  const normPath = (p) => String(p || "").replace(/[\\/]+$/, "");

  try { S.projects = JSON.parse(localStorage.getItem("aperture.projects") || "[]"); } catch (_) { S.projects = []; }
  const saveProjects = () => { try { localStorage.setItem("aperture.projects", JSON.stringify(S.projects)); } catch (_) {} };
  const rememberProject = (p) => { const c = normPath(p); if (c && !S.projects.some((x) => x.toLowerCase() === c.toLowerCase())) { S.projects.push(c); saveProjects(); } };

  async function api(path, opts = {}) {
    const init = { method: opts.method || "GET", headers: opts.body !== undefined ? { "Content-Type": "application/json" } : {} };
    if (opts.body !== undefined) init.body = JSON.stringify(opts.body);
    const res = await fetch(path, init);
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw Object.assign(new Error(data.error || `HTTP ${res.status}`), { status: res.status, data });
    return data;
  }

  const currentMemberObj = () => ((S.detail && S.detail.session && S.detail.session.members) || []).find((m) => m.name === S.member) || null;

  function slotHealthInfo(slot, recMap, now) {
    const r = recMap[slot];
    if (r && r.auth_blocked) return { cls: "err", label: `${slot} · auth`, blocked: true, rec: r };
    if (r && r.cooldown_until_epoch_secs && r.cooldown_until_epoch_secs > now) return { cls: "warn", label: `${slot} · ${r.cooldown_until_epoch_secs - now}s`, blocked: true, rec: r };
    return { cls: "ok", label: slot, blocked: false, rec: r };
  }

  async function loadStatus() {
    S.status = await api("/api/status");
    $("verTag").textContent = `v${S.status.version || "0.1.0"}`;
    if (S.status.default_repo) { rememberProject(S.status.default_repo); if (!S.activeProject) S.activeProject = normPath(S.status.default_repo); }
    if (S.status.default_repo_branch) S.activeBranch = S.status.default_repo_branch;
    const recMap = Object.fromEntries((S.status.economy_records || []).map((r) => [r.slot, r])), now = Math.floor(Date.now() / 1000);
    let summary = "ok";
    for (const p of S.status.profiles || []) {
      const h = slotHealthInfo(p.slot, recMap, now);
      if (h.cls === "err") summary = "err"; else if (h.cls === "warn" && summary !== "err") summary = "warn";
    }
    $("healthSummaryDot").className = `dot ${summary}`;
    if (Pop()) Pop().renderEconomyCards();
    syncComposerUi();
  }

  async function unblockSlot(slot) {
    try { const r = await api("/api/economy/clear", { method: "POST", body: { slot } }); setStatus(r.cleared ? `Unblocked ${slot}` : `${slot} ready`); await Promise.all([loadStatus(), Pop() && Pop().loadUsageTable()]); }
    catch (e) { setStatus(`Unblock error: ${e.message}`); }
  }

  // On-Demand Right Inspector
  const INSP_TITLES = { paneDiff: "Worktree Changes & Merge", paneStage: "Deliverables & Red-Pen", paneBoard: "Shared #seq Board", paneTrace: "Trace & Provider Quota" };

  function openInspector(paneId) {
    if (S.inspectorPane === paneId && !$("rightRail").hidden) { closeInspector(); return; }
    S.inspectorPane = paneId; $("rightRail").hidden = false;
    $("workbenchGrid").classList.add("with-inspector");
    $("inspTitle").textContent = INSP_TITLES[paneId] || "Inspector";
    document.querySelectorAll(".insp-btn").forEach((b) => b.classList.toggle("active", b.dataset.pane === paneId));
    document.querySelectorAll(".obs-pane").forEach((p) => p.classList.toggle("active", p.id === paneId));
    if (paneId === "paneTrace") loadEconomyAndTrace();
    else if (paneId === "paneDiff" && Stage()) Stage().inspectDiff();
    else if (paneId === "paneStage" && Stage()) Stage().refreshSession(Boolean(currentMemberObj() && currentMemberObj().workspace_mode === "share"));
  }

  function closeInspector() {
    S.inspectorPane = null; $("rightRail").hidden = true;
    $("workbenchGrid").classList.remove("with-inspector", "wide-right");
    document.querySelectorAll(".insp-btn").forEach((b) => b.classList.remove("active"));
  }

  // Project -> Thread Sidebar Tree & Draft Mode
  async function loadSessionsList() {
    S.sessions = (await api("/api/sessions")).sessions || [];
    for (const s of S.sessions) if (s.project_root) rememberProject(s.project_root);
    if (!S.activeProject && S.sessions.length) S.activeProject = normPath(S.sessions[S.sessions.length - 1].project_root);
    renderProjectTree();
  }

  function openDraftThread(projectPath) {
    if (projectPath) { rememberProject(projectPath); S.activeProject = normPath(projectPath); }
    if (S.es) { S.es.close(); S.es = null; $("sseDot").className = "dot"; $("sseLabel").textContent = "draft"; }
    S.sessionId = null; S.detail = null; S.member = "main";
    $("badgeBoard").hidden = true;
    if (Stage()) Stage().clearDraft();
    renderProjectTree(); renderHeaderAndMembers(); renderTranscript(); syncComposerUi();
    $("promptInput").focus();
  }

  async function selectSession(id) {
    S.sessionId = id; S.multiSlots = [];
    await refreshDetail();
    connectSse(id);
    renderProjectTree();
    const cur = currentMemberObj();
    if (Stage()) Stage().refreshSession(Boolean(cur && cur.workspace_mode === "share"));
    if (S.inspectorPane === "paneDiff" && Stage()) Stage().inspectDiff();
  }

  function renderProjectTree() {
    const tree = $("projectTree");
    tree.innerHTML = "";
    const groups = new Map();
    for (const p of S.projects) groups.set(p.toLowerCase(), { path: p, items: [] });
    if (S.activeProject && !groups.has(S.activeProject.toLowerCase())) groups.set(S.activeProject.toLowerCase(), { path: S.activeProject, items: [] });
    for (const s of S.sessions) {
      const rp = normPath(s.project_root || S.activeProject || "Project"), k = rp.toLowerCase();
      if (!groups.has(k)) groups.set(k, { path: rp, items: [] });
      groups.get(k).items.push(s);
    }

    for (const g of groups.values()) {
      const wrap = el("div", "proj-group"), head = el("div", "proj-head"), folderSvg = el("span", "");
      head.title = g.path;
      folderSvg.innerHTML = '<svg viewBox="0 0 16 16" class="ico"><path d="M1.8 4.2h4.2l1.4 1.6h6.8v7.2H1.8z"/></svg>';
      const addBtn = el("button", "proj-add", "+");
      addBtn.title = `New thread in ${baseName(g.path)}`;
      addBtn.onclick = (e) => { e.stopPropagation(); openDraftThread(g.path); };
      head.append(folderSvg.firstChild, el("span", "ellipsis", baseName(g.path)), addBtn);
      head.onclick = () => openDraftThread(g.path);
      wrap.appendChild(head);

      for (const s of g.items.slice().reverse()) {
        const isAct = s.session_id === S.sessionId;
        const hasLive = S.runningSessions.has(s.session_id) || Object.keys(S.live).some((k) => k.startsWith(`${s.session_id}::`)) ||
          (isAct && S.detail && (S.detail.active_members || []).length > 0);
        const members = s.members || [], hasShare = members.some((m) => m.workspace_mode === "share");
        const eng = (members.find((m) => m.active_engine) || {}).active_engine;

        const row = el("div", "thread-row" + (isAct ? " active" : ""));
        const titleSpan = el("span", "thread-title", s.title || s.session_id);
        row.append(el("span", "dot " + (hasLive ? "pulse" : hasShare ? "warn" : "")), titleSpan);
        if (eng) row.appendChild(el("span", "thread-eng", eng));

        const acts = el("span", "thread-actions"), renBtn = el("button", "act-ico", "✎"), delBtn = el("button", "act-ico del", "×");
        renBtn.title = "Rename thread";
        renBtn.onclick = (e) => { e.stopPropagation(); beginInlineRename(titleSpan, s.session_id, s.title || s.session_id); };
        delBtn.title = "Delete thread & release worktrees";
        delBtn.onclick = async (e) => { e.stopPropagation(); await deleteThread(s.session_id); };
        acts.append(renBtn, delBtn);
        row.appendChild(acts);
        row.onclick = () => selectSession(s.session_id);
        wrap.appendChild(row);
      }
      tree.appendChild(wrap);
    }
  }

  function beginInlineRename(targetEl, sid, currentTitle) {
    const inp = Object.assign(el("input", "mono"), { value: currentTitle || "", style: "height:22px;padding:1px 6px;font-size:12px;width:150px" });
    targetEl.replaceWith(inp); inp.focus(); inp.select();
    let done = false;
    const finish = async (save) => {
      if (done) return; done = true;
      const next = inp.value.trim();
      if (save && next && next !== currentTitle) {
        try { await api(`/api/sessions/${encodeURIComponent(sid)}`, { method: "PUT", body: { title: next } }); } catch (e) { setStatus(e.message); }
      }
      await loadSessionsList();
      if (S.sessionId === sid) await refreshDetail();
    };
    inp.addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); finish(true); } else if (e.key === "Escape") { e.preventDefault(); finish(false); } });
    inp.addEventListener("blur", () => finish(true));
  }

  async function deleteThread(sid) {
    try { await api(`/api/sessions/${encodeURIComponent(sid)}`, { method: "DELETE" }); S.runningSessions.delete(sid); await loadSessionsList(); if (S.sessionId === sid) openDraftThread(S.activeProject); }
    catch (e) { setStatus(`Delete failed: ${e.message}`); }
  }

  // Detail, Header, Parallel Member Strip & Composer Sync
  async function refreshDetail(finishedLive, finishedMember, doneEv) {
    if (!S.sessionId) return;
    S.detail = await api(`/api/sessions/${encodeURIComponent(S.sessionId)}`);
    if (S.detail.session.project_root) S.activeProject = normPath(S.detail.session.project_root);
    const members = S.detail.session.members || [];
    if (!members.some((m) => m.name === S.member)) S.member = members.length ? members[0].name : "main";

    if (finishedLive && finishedMember) {
      const mTurns = (S.detail.transcript || []).filter((t) => t.member === finishedMember), last = mTurns[mTurns.length - 1];
      if (doneEv && doneEv.status === "completed" && last) {
        S.turnMeta[metaKey(S.sessionId, finishedMember, last.seq)] = { thinking: finishedLive.thinking, tools: finishedLive.tools, alerts: finishedLive.alerts };
        delete S.lastAlerts[`${S.sessionId}::${finishedMember}`];
      } else {
        const extra = doneEv && doneEv.error_message ? [{ level: "alert", text: `[${doneEv.status}] ${doneEv.error_message}` }] : [];
        S.lastAlerts[`${S.sessionId}::${finishedMember}`] = [...finishedLive.alerts, ...extra];
      }
    }

    const bCount = (S.detail.board || []).length;
    $("badgeBoard").hidden = !bCount; $("badgeBoard").textContent = String(bCount);
    if (Stage()) Stage().syncMemberFilter(members);
    renderHeaderAndMembers(); renderTranscript(); renderBoard(S.detail.board || []); syncComposerUi();
  }

  function renderHeaderAndMembers() {
    $("crumbProject").textContent = baseName(S.activeProject);
    const sess = S.detail && S.detail.session, cur = currentMemberObj();
    $("crumbThread").textContent = sess ? (sess.title || sess.session_id) : "New thread";
    $("btnSpawnAgent").hidden = !sess;

    const branch = (S.detail && S.detail.git_branch) || S.activeBranch || "";
    const isShare = sess ? Boolean(cur && cur.workspace_mode === "share") : S.draftMode === "share";
    const envTxt = isShare ? `Worktree${cur && cur.lease_id ? " · " + cur.lease_id.slice(0, 8) : ""}` : "Local";
    $("headerBranchBadge").textContent = branch ? `${envTxt} · ${branch}` : envTxt;

    const strip = $("memberStrip"), members = (sess && sess.members) || [];
    strip.innerHTML = ""; strip.hidden = members.length <= 1;
    if (members.length > 1) {
      const activeSet = new Set((S.detail && S.detail.active_members) || []);
      for (const m of members) {
        const running = activeSet.has(m.name) || Boolean(S.live[liveKey(m.name)]);
        const pill = el("div", "m-pill" + (m.name === S.member ? " active" : ""));
        const slotLbl = m.active_engine ? Pop().friendlySlot(`${m.active_engine}:${m.active_profile || "default"}`) : m.workspace_mode;
        pill.append(el("span", "dot " + (running ? "pulse" : "ok")), el("span", "", `@${m.name}`), el("span", "badge", slotLbl));
        const rm = el("button", "act-ico del", "×");
        rm.title = `Remove @${m.name} & release worktree`;
        rm.onclick = async (e) => {
          e.stopPropagation();
          try { await api(`/api/sessions/${encodeURIComponent(S.sessionId)}/members/${encodeURIComponent(m.name)}?release=true`, { method: "DELETE" }); await refreshDetail(); }
          catch (err) { setStatus(err.message); }
        };
        pill.appendChild(rm);
        pill.onclick = () => focusMember(m.name);
        strip.appendChild(pill);
      }
    }
  }

  function focusMember(name) {
    if (!S.detail || !(S.detail.session.members || []).some((m) => m.name === name)) return;
    S.member = name;
    renderHeaderAndMembers(); renderTranscript(); syncComposerUi();
    const cur = currentMemberObj();
    if (Stage()) Stage().probeDiffBadge(Boolean(cur && cur.workspace_mode === "share"));
    if (S.inspectorPane === "paneDiff" && Stage()) Stage().inspectDiff();
  }

  function syncComposerUi() {
    const pop = Pop();
    if (!pop) return;
    const recMap = Object.fromEntries(((S.status && S.status.economy_records) || []).map((r) => [r.slot, r])), now = Math.floor(Date.now() / 1000);
    if (!S.sessionId && S.multiSlots.length >= 2) {
      $("providerPillText").textContent = `${S.multiSlots.length} Providers Parallel`;
      $("providerDot").className = "dot warn";
    } else {
      $("providerPillText").textContent = pop.friendlySlot(S.slot) + (S.model ? ` · ${S.model}` : "");
      $("providerDot").className = "dot " + (S.slot === "auto" ? "ok" : slotHealthInfo(S.slot, recMap, now).cls);
    }
    const cur = currentMemberObj();
    const isShare = S.sessionId ? Boolean(cur && cur.workspace_mode === "share") : S.draftMode === "share";
    $("workspacePillText").textContent = isShare ? "Worktree" : "Local";
    $("effortPillText").textContent = pop.effortLabel(S.thinking);

    const chips = $("composerChips");
    chips.innerHTML = "";
    const addChip = (label, onRemove) => {
      const c = el("span", "mount-chip"); c.appendChild(el("span", "", label));
      if (onRemove) { const x = el("button", "", "×"); x.onclick = onRemove; c.appendChild(x); }
      chips.appendChild(c);
    };
    if (!S.sessionId && S.multiSlots.length >= 2) addChip(`Parallel Worktrees: ${S.multiSlots.map(pop.friendlySlot).join(" + ")}`, () => { S.multiSlots = []; syncComposerUi(); });
    else if (S.sessionId && cur && cur.active_engine && S.slot !== "auto" && `${cur.active_engine}:${cur.active_profile || "default"}` !== S.slot) {
      addChip(`Handoff -> ${pop.friendlySlot(S.slot)}`, () => { S.slot = "auto"; syncComposerUi(); });
    }
    if (S.skill) addChip(`Skill: ${S.skill}`, () => { S.skill = ""; syncComposerUi(); });
    const dirs = S.sessionId ? ((S.detail && S.detail.extra_dirs) || []) : S.pendingExtraDirs;
    dirs.forEach((d, idx) => addChip(`Dir: ${baseName(d)}`, !S.sessionId ? () => { S.pendingExtraDirs.splice(idx, 1); syncComposerUi(); } : null));
    chips.hidden = !chips.children.length;

    const activeSet = new Set((S.detail && S.detail.active_members) || []);
    const running = Boolean(S.sessionId && (activeSet.has(S.member) || S.live[liveKey(S.member)]));
    $("btnSendTurn").hidden = running; $("btnStopTurn").hidden = !running;
  }

  // Conversation Stream & Telemetry
  function appendTelemetryDom(container, meta, openThink) {
    if (!meta) return;
    if (meta.thinking) {
      const det = el("details", "think-box"); if (openThink) det.open = true;
      det.append(el("summary", "", `Thought process (${meta.thinking.length} chars)`), el("div", "think-content", meta.thinking));
      container.appendChild(det);
    }
    if (meta.tools && meta.tools.length) {
      const tl = el("div", "tool-list");
      for (const t of meta.tools) {
        const det = el("details", "tool-pill" + (t.is_error ? " err" : "")), sum = document.createElement("summary");
        const dur = t.duration_ms != null ? `${t.duration_ms}ms` : t.done ? "done" : "running";
        sum.append(el("span", "dot " + (t.is_error ? "err" : t.done ? "ok" : "pulse")), el("span", "amber-txt", t.tool_name), el("span", "hint ellipsis flex-1", t.args_summary || ""), el("span", "badge", dur));
        det.appendChild(sum);
        if (t.output) det.appendChild(el("div", "tool-out", t.output));
        tl.appendChild(det);
      }
      container.appendChild(tl);
    }
    for (const a of (meta.alerts || [])) container.appendChild(el("div", `card ${a.level}`, a.text));
  }

  function renderTranscript() {
    const box = $("chatStream"), md = (t) => (Pop() ? Pop().renderMarkdown(t) : el("div", "card-body", t));
    box.innerHTML = "";
    const turns = ((S.detail && S.detail.transcript) || []).filter((t) => t.member === S.member);
    const live = S.sessionId ? S.live[liveKey(S.member)] : null;
    const trailing = S.sessionId ? (S.lastAlerts[liveKey(S.member)] || []) : (S.lastAlerts["draft"] || []);

    if (!turns.length && !live && !trailing.length) {
      const hero = el("div", "draft-hero"), lens = el("div", ""), grid = el("div", "starter-grid");
      lens.innerHTML = '<svg viewBox="0 0 24 24" class="hero-lens"><circle cx="12" cy="12" r="10" stroke="#E59A38" stroke-width="1.6" fill="#121417"/><polygon points="12,5 18,8.5 18,15.5 12,19 6,15.5 6,8.5" stroke="#E59A38" stroke-width="1.1" fill="none" opacity="0.75"/><circle cx="12" cy="12" r="2.8" fill="#38A39D"/></svg>';
      const modeName = (S.sessionId ? (currentMemberObj() && currentMemberObj().workspace_mode === "share") : S.draftMode === "share") ? "Isolated Git Worktree" : "Local Checkout";
      hero.append(lens.firstChild, el("h2", "hero-title", `Build in ${baseName(S.activeProject)}`), el("div", "hero-sub", `${S.activeProject || "Current Repository"} · ${modeName}`));
      ["梳理当前仓库核心架构与模块边界", "检查未提交改动并运行测试验证", "在独立 Worktree 中实现并自测新功能"].forEach((txt) => {
        const b = el("button", "starter-chip", txt);
        b.onclick = () => { $("promptInput").value = txt; autoResizePrompt(); $("promptInput").focus(); };
        grid.appendChild(b);
      });
      hero.append(grid, el("div", "hero-keys", "Enter 发送  ·  Shift+Enter 换行  ·  Ctrl+Enter 后台并发新建  ·  Ctrl+Shift+X 切换 Local / Worktree"));
      box.appendChild(hero);
      return;
    }

    const col = el("div", "chat-col");
    let prevSlot = null;
    for (const t of turns) {
      col.appendChild(el("div", "turn-user", t.user_prompt));
      const a = el("div", "turn-assistant"), meta = el("div", "turn-meta");
      meta.appendChild(el("span", "prov-tag", Pop() ? Pop().friendlySlot(t.slot) : t.slot));
      if (prevSlot && prevSlot !== t.slot) meta.appendChild(el("span", "badge share", `switched from ${Pop() ? Pop().friendlySlot(prevSlot) : prevSlot}`));
      prevSlot = t.slot;
      a.appendChild(meta);
      appendTelemetryDom(a, S.turnMeta[metaKey(S.sessionId, t.member, t.seq)], false);
      a.appendChild(md(t.assistant_text));
      col.appendChild(a);
    }
    for (const al of trailing) col.appendChild(el("div", `card ${al.level}`, al.text));

    if (live) {
      if (live.userPrompt) col.appendChild(el("div", "turn-user", live.userPrompt));
      const lc = el("div", "turn-assistant"), lm = el("div", "turn-meta");
      lm.append(el("span", "dot pulse"), el("span", "amber-txt", live.slotHint || "Running..."));
      lc.appendChild(lm);
      appendTelemetryDom(lc, live, true);
      if (live.text) lc.appendChild(md(live.text));
      col.appendChild(lc);
    }
    box.appendChild(col);
    box.scrollTop = box.scrollHeight;
  }

  // SSE Streaming & Zero-Ceremony Auto-Thread Turn Submission
  function ensureLiveState(member, sid = S.sessionId) {
    const k = liveKey(member, sid);
    if (!S.live[k]) S.live[k] = { userPrompt: "", slotHint: "", thinking: "", text: "", tools: [], alerts: [] };
    return S.live[k];
  }

  function connectSse(id) {
    if (S.es) S.es.close();
    const es = new EventSource(`/api/sessions/${encodeURIComponent(id)}/events`);
    S.es = es;
    es.onopen = () => { $("sseDot").className = "dot ok"; $("sseLabel").textContent = "live"; };
    es.onerror = () => { $("sseDot").className = "dot err"; $("sseLabel").textContent = "retry"; };
    es.onmessage = (msg) => {
      const data = JSON.parse(msg.data);
      if (Stage()) Stage().onSseEvent(data);
      if (data.kind === "board_post" || data.kind === "wakeup_completed") {
        refreshDetail();
        if (data.kind === "wakeup_completed" && Stage()) Stage().refreshSession(Boolean(currentMemberObj() && currentMemberObj().workspace_mode === "share"));
        return;
      }
      if (data.event) onLiveEvent(id, data.member || "main", data.event);
    };
    return es;
  }

  function connectSseAndWaitOpen(id, timeoutMs = 250) {
    const es = connectSse(id);
    return new Promise((resolve) => {
      let done = false; const fin = () => { if (!done) { done = true; resolve(); } };
      setTimeout(fin, timeoutMs); es.addEventListener("open", fin, { once: true }); es.addEventListener("error", fin, { once: true });
    });
  }

  async function onLiveEvent(sid, member, ev) {
    const lv = ensureLiveState(member, sid);
    if (ev.type === "session_ready") { lv.slotHint = `${Pop() ? Pop().friendlySlot(ev.engine) : ev.engine} · ${ev.native_session_id.slice(0, 10)}`; renderProjectTree(); }
    else if (ev.type === "thinking_delta") lv.thinking += ev.text || "";
    else if (ev.type === "text_delta") lv.text += ev.text || "";
    else if (ev.type === "tool_start") lv.tools.push({ call_id: ev.call_id, tool_name: ev.tool_name, args_summary: ev.args_summary, output: "", duration_ms: null, is_error: false, done: false });
    else if (ev.type === "tool_update") { const t = lv.tools.find((x) => x.call_id === ev.call_id) || lv.tools[lv.tools.length - 1]; if (t) t.output = ev.output_preview || t.output; }
    else if (ev.type === "tool_end") {
      let t = lv.tools.find((x) => x.call_id === ev.call_id);
      if (!t) { t = { call_id: ev.call_id, tool_name: ev.tool_name, args_summary: "" }; lv.tools.push(t); }
      Object.assign(t, { done: true, is_error: Boolean(ev.is_error), duration_ms: ev.duration_ms, output: ev.output_preview || t.output });
    } else if (ev.type === "retry") lv.alerts.push({ level: "warn", text: `[retry ${ev.attempt}] ${ev.message}` });
    else if (ev.type === "warning") lv.alerts.push({ level: "warn", text: `[warning] ${ev.message}` });
    else if (ev.type === "error") lv.alerts.push({ level: "alert", text: `[error] ${ev.message}` });
    else if (ev.type === "turn_completed") {
      const finished = S.live[liveKey(member, sid)];
      delete S.live[liveKey(member, sid)]; S.runningSessions.delete(sid);
      setStatus(ev.status === "completed" ? "" : `@${member} ${ev.status}`);
      await Promise.all([loadStatus(), loadSessionsList()]);
      if (sid === S.sessionId) {
        await refreshDetail(finished, member, ev);
        const cur = currentMemberObj();
        if (Stage()) Stage().refreshSession(Boolean(cur && cur.workspace_mode === "share"));
      }
      return;
    }
    if (sid === S.sessionId && member === S.member) { renderTranscript(); syncComposerUi(); }
  }

  function startTurnApi(sid, member, slot, prompt) {
    const fallback = S.fallback.split(",").map((s) => s.trim()).filter(Boolean);
    return api(`/api/sessions/${encodeURIComponent(sid)}/turns`, {
      method: "POST", body: { member, engine: slot || "auto", fallback, skill: S.skill || null, model: S.model || null, thinking: S.thinking || null, prompt },
    });
  }

  async function submitTurn({ background = false } = {}) {
    const prompt = $("promptInput").value;
    if (!prompt.trim() || S.submitting) return;
    S.submitting = true;
    $("promptInput").value = ""; autoResizePrompt();
    delete S.lastAlerts["draft"];

    try {
      if (!S.sessionId) {
        setStatus("Creating thread...");
        const used = new Set(), isMulti = S.multiSlots.length >= 2;
        const dispatches = isMulti ? S.multiSlots.map((slot) => ({ slot, member: Pop().safeMemberFromSlot(slot, used) })) : [{ slot: S.slot, member: "main" }];
        const body = isMulti
          ? { repo: S.activeProject || null, add_default_member: false, initial_members: dispatches.map((d) => ({ name: d.member, mode: "share", include_dirty: S.draftIncludeDirty })) }
          : { repo: S.activeProject || null, add_default_member: true, mode: S.draftMode, include_dirty: S.draftIncludeDirty };

        const created = await api("/api/sessions", { method: "POST", body }), newId = created.session_id;
        for (const dir of S.pendingExtraDirs.splice(0)) await api(`/api/sessions/${encodeURIComponent(newId)}/workspace-dirs`, { method: "POST", body: { add_dir: dir } });
        S.multiSlots = [];

        if (background) {
          S.runningSessions.add(newId);
          await Promise.all(dispatches.map((d) => startTurnApi(newId, d.member, d.slot, prompt)));
          await loadSessionsList();
          openDraftThread(S.activeProject); setStatus("Background thread started");
        } else {
          S.sessionId = newId;
          S.detail = { session: created.session, transcript: [], board: [], active_members: dispatches.map((d) => d.member), git_branch: S.activeBranch, extra_dirs: [] };
          S.member = dispatches[0].member;
          for (const d of dispatches) ensureLiveState(d.member, newId).userPrompt = prompt;
          renderHeaderAndMembers(); renderTranscript(); syncComposerUi();
          await connectSseAndWaitOpen(newId, 250);
          await Promise.all(dispatches.map((d) => startTurnApi(newId, d.member, d.slot, prompt)));
          setStatus(""); await loadSessionsList();
        }
      } else if (background) {
        const bgSid = S.sessionId, bgMember = S.member, bgSlot = S.slot;
        S.runningSessions.add(bgSid);
        await startTurnApi(bgSid, bgMember, bgSlot, prompt);
        await loadSessionsList();
        openDraftThread(S.activeProject); setStatus("Dispatched in background");
      } else {
        delete S.lastAlerts[liveKey(S.member)];
        ensureLiveState(S.member).userPrompt = prompt;
        renderTranscript(); syncComposerUi();
        await startTurnApi(S.sessionId, S.member, S.slot, prompt);
        setStatus("");
      }
    } catch (e) {
      $("promptInput").value = prompt; autoResizePrompt();
      if (S.sessionId) { delete S.live[liveKey(S.member)]; S.lastAlerts[liveKey(S.member)] = [{ level: "alert", text: e.message }]; }
      else S.lastAlerts["draft"] = [{ level: "alert", text: e.message }];
      renderTranscript(); syncComposerUi(); setStatus(e.message);
    } finally { S.submitting = false; }
  }

  async function addParallelMember(name, mode, includeDirty, switchSlot) {
    if (!S.sessionId) return;
    try {
      await api(`/api/sessions/${encodeURIComponent(S.sessionId)}/members`, { method: "POST", body: { name, mode, include_dirty: includeDirty } });
      S.member = name; if (switchSlot) S.slot = switchSlot;
      await refreshDetail();
    } catch (e) { setStatus(e.message); }
  }

  async function attachExtraDir(dir) {
    if (!S.sessionId) { S.pendingExtraDirs.push(dir); syncComposerUi(); return; }
    try {
      const res = await api(`/api/sessions/${encodeURIComponent(S.sessionId)}/workspace-dirs`, { method: "POST", body: { add_dir: dir } });
      if (S.detail) S.detail.extra_dirs = res.extra_dirs || [];
      syncComposerUi();
    } catch (e) { setStatus(e.message); }
  }

  // Board, Economy & Trace
  function renderBoard(posts) {
    const box = $("boardList"); box.innerHTML = "";
    if (!posts.length) { box.appendChild(el("div", "hint mono", "Shared #seq board is lazy-created on first post.")); return; }
    for (const p of posts) {
      const c = el("div", "card"), h = el("div", "card-head");
      h.append(el("span", "amber-txt", `#${p.seq} @${p.author}`), el("span", "", (p.mentions || []).map((m) => `@${m}`).join(" ")));
      c.append(h, el("div", "card-body", p.body)); box.appendChild(c);
    }
  }
  const loadEconomyAndTrace = () => Promise.all([loadStatus(), Pop() && Pop().loadUsageTable(), Pop() && Pop().loadTrace()]);

  // Controls, IME-Safe Enter Key & Global Shortcuts
  function autoResizePrompt() { const ta = $("promptInput"); ta.style.height = "auto"; ta.style.height = `${Math.min(200, Math.max(46, ta.scrollHeight || 46))}px`; }
  function toggleLeftRail() { const h = !$("leftRail").hidden; $("leftRail").hidden = h; $("workbenchGrid").classList.toggle("hide-left", h); }

  $("btnToggleLeft").onclick = toggleLeftRail;
  $("btnNewThread").onclick = () => openDraftThread(S.activeProject);
  $("btnAddProject").onclick = () => Pop() && Pop().openProjectModal(S.activeProject);
  $("crumbThread").onclick = () => { if (S.sessionId && S.detail) beginInlineRename($("crumbThread"), S.sessionId, S.detail.session.title || S.sessionId); };
  $("btnCloseInspector").onclick = closeInspector;
  $("btnWideStage").onclick = () => $("workbenchGrid").classList.toggle("wide-right");
  document.querySelectorAll(".insp-btn").forEach((b) => { b.onclick = () => openInspector(b.dataset.pane); });

  $("promptInput").addEventListener("input", autoResizePrompt);
  $("promptInput").addEventListener("keydown", (e) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Enter" && !e.shiftKey && !e.altKey) { e.preventDefault(); submitTurn({ background: Boolean(e.ctrlKey || e.metaKey) }); }
  });
  $("btnSendTurn").onclick = () => submitTurn({ background: false });
  $("btnStopTurn").onclick = async () => {
    if (!S.sessionId) return;
    try { await api(`/api/sessions/${encodeURIComponent(S.sessionId)}/cancel`, { method: "POST", body: { member: S.member } }); setStatus("Stopped"); }
    catch (e) { setStatus(e.message); }
  };
  $("btnPostBoard").onclick = async () => {
    const body = $("boardBody").value.trim();
    if (!S.sessionId || !body) return;
    try { await api(`/api/sessions/${encodeURIComponent(S.sessionId)}/board`, { method: "POST", body: { author: $("boardAuthor").value.trim() || "user", body, wake: $("boardWake").checked } }); $("boardBody").value = ""; await refreshDetail(); }
    catch (e) { setStatus(e.message); }
  };
  $("boardBody").addEventListener("keydown", (e) => { if (!e.isComposing && (e.ctrlKey || e.metaKey || !e.shiftKey) && e.key === "Enter") { e.preventDefault(); $("btnPostBoard").click(); } });
  $("btnRefreshEconomy").onclick = loadEconomyAndTrace;
  $("btnRefreshTrace").onclick = () => Pop() && Pop().loadTrace();

  window.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { if (Pop()) Pop().closePopover(); $("projectModal").hidden = true; $("slotsDrawer").hidden = true; $("skillsDrawer").hidden = true; return; }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") { e.preventDefault(); openDraftThread(S.activeProject); return; }
    if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === "x") {
      e.preventDefault();
      if (!S.sessionId) { S.draftMode = S.draftMode === "share" ? "inherit" : "share"; renderHeaderAndMembers(); renderTranscript(); syncComposerUi(); }
      else if (Pop()) $("btnWorkspacePill").click();
      return;
    }
    const tag = (document.activeElement && document.activeElement.tagName) || "";
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || (document.activeElement && document.activeElement.isContentEditable)) return;
    if (e.key === "[" && !e.ctrlKey && !e.metaKey && !e.altKey) toggleLeftRail();
    if (e.key === "]" && !e.ctrlKey && !e.metaKey && !e.altKey) (S.inspectorPane ? closeInspector() : openInspector("paneDiff"));
  });

  if (Pop()) Pop().init({
    api, getState: () => S, slotHealthInfo, unblockSlot, reloadStatus: loadStatus,
    syncComposerUi: () => { renderHeaderAndMembers(); renderTranscript(); syncComposerUi(); },
    currentMemberObj, openInspector, addParallelMember, attachExtraDir,
    selectProjectForDraft: (path) => openDraftThread(path),
  });

  if (Stage()) Stage().init({
    api, getSessionId: () => S.sessionId, getMember: () => S.member, setStatus, focusMember, refreshDetail: () => refreshDetail(),
    getTurnOverrides: () => ({ engine: S.slot === "auto" ? null : S.slot, model: S.model || null, thinking: S.thinking || null }),
    notifyRedPenTurn: (member, label) => { ensureLiveState(member).userPrompt = label; focusMember(member); },
  });

  (async () => {
    try { await loadStatus(); await loadSessionsList(); openDraftThread(S.activeProject); }
    catch (e) { setStatus(`Startup error: ${e.message}`); }
  })();
})();
