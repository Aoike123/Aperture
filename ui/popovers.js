// Aperture T3 Code Contextual Popover Pills & Native Git Project Folder Browser
(() => {
  const $ = (id) => document.getElementById(id);
  const el = (tag, cls, txt) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (txt !== undefined) n.textContent = txt;
    return n;
  };

  const ENGINE_NAMES = { pi: "Pi", codex: "Codex", agy: "Antigravity", claude: "Claude Code" };
  const EFFORT_LABELS = { "": "Default", off: "Off", low: "Low", medium: "Medium", high: "High", xhigh: "Max" };

  function friendlySlot(slot) {
    if (!slot || slot === "auto") return "Auto Rotate";
    const [eng, prof] = String(slot).split(":");
    const base = ENGINE_NAMES[eng] || eng;
    return prof && prof !== "default" ? `${base} · ${prof}` : base;
  }

  function safeMemberFromSlot(slot, used) {
    const raw = String(slot || "agent").replace(":default", "").replace(/[^a-zA-Z0-9_-]+/g, "-").replace(/^-+|-+$/g, "") || "agent";
    let candidate = raw, idx = 2;
    while (used.has(candidate)) candidate = `${raw}-${idx++}`;
    used.add(candidate);
    return candidate;
  }

  // Safe Dependency-Free Markdown Renderer (Fenced Code + Copy, Headings, Lists, Bold, Inline Code)
  function appendInlineMd(parent, line) {
    const rx = /(`[^`]+`|\*\*[^*]+\*\*)/g;
    let last = 0, m;
    while ((m = rx.exec(line)) !== null) {
      if (m.index > last) parent.appendChild(document.createTextNode(line.slice(last, m.index)));
      const tok = m[0];
      parent.appendChild(tok.startsWith("`") ? el("code", "md-inline-code", tok.slice(1, -1)) : el("strong", "", tok.slice(2, -2)));
      last = rx.lastIndex;
    }
    if (last < line.length) parent.appendChild(document.createTextNode(line.slice(last)));
  }

  function renderMarkdown(raw) {
    const root = el("div", "md-body");
    for (const part of String(raw || "").split(/(```[\s\S]*?```|```[\s\S]*$)/g)) {
      if (!part) continue;
      if (part.startsWith("```")) {
        const inner = part.endsWith("```") ? part.slice(3, -3) : part.slice(3), nl = inner.indexOf("\n");
        const lang = (nl >= 0 ? inner.slice(0, nl) : "").trim() || "code", code = nl >= 0 ? inner.slice(nl + 1) : inner;
        const box = el("div", "md-code"), head = el("div", "md-code-head"), copyBtn = el("button", "mini-btn", "Copy");
        copyBtn.onclick = () => { if (navigator.clipboard) navigator.clipboard.writeText(code); copyBtn.textContent = "Copied"; setTimeout(() => { copyBtn.textContent = "Copy"; }, 1200); };
        head.append(el("span", "", lang), copyBtn);
        const pre = document.createElement("pre"); pre.appendChild(el("code", "", code));
        box.append(head, pre); root.appendChild(box);
      } else {
        let listEl = null;
        for (const ln of part.replace(/\r\n/g, "\n").split("\n")) {
          if (!ln.trim()) { listEl = null; continue; }
          const hm = ln.match(/^(#{1,3})\s+(.+)$/), bm = ln.match(/^\s*[-*]\s+(.+)$/);
          if (hm) { listEl = null; const h = el("div", "md-h"); appendInlineMd(h, hm[2]); root.appendChild(h); }
          else if (bm) { if (!listEl) { listEl = document.createElement("ul"); root.appendChild(listEl); } const li = document.createElement("li"); appendInlineMd(li, bm[1]); listEl.appendChild(li); }
          else if (ln.startsWith("> ")) { listEl = null; const q = el("blockquote", "md-quote"); appendInlineMd(q, ln.slice(2)); root.appendChild(q); }
          else { listEl = null; const p = document.createElement("p"); appendInlineMd(p, ln); root.appendChild(p); }
        }
      }
    }
    return root;
  }

  const P = { ctx: null, activeKind: null, anchor: null, fsParent: null, fsCurrent: "" };

  function closePopover() {
    const host = $("popoverHost");
    if (host) { host.hidden = true; host.innerHTML = ""; }
    document.querySelectorAll(".c-pill.open").forEach((b) => b.classList.remove("open"));
    P.activeKind = null;
    P.anchor = null;
  }

  function openPopover(anchor, kind, renderFn) {
    if (P.activeKind === kind) { closePopover(); return; }
    closePopover();
    P.activeKind = kind;
    P.anchor = anchor;
    if (anchor.classList.contains("c-pill")) anchor.classList.add("open");

    const host = $("popoverHost");
    host.innerHTML = "";
    renderFn(host);
    host.hidden = false;

    const r = anchor.getBoundingClientRect();
    const w = Math.min(350, window.innerWidth - 20);
    const left = Math.max(10, Math.min(window.innerWidth - w - 10, r.left));
    host.style.left = `${left}px`;
    if (r.top > 250) {
      host.style.top = "auto";
      host.style.bottom = `${Math.max(10, window.innerHeight - r.top + 8)}px`;
    } else {
      host.style.bottom = "auto";
      host.style.top = `${r.bottom + 6}px`;
    }
  }

  // 1. Provider / Model / Parallel Multi-Engine Popover
  function renderProviderPopover(host) {
    const S = P.ctx.getState();
    const isDraft = !S.sessionId;
    const profiles = (S.status && S.status.profiles) || [];
    const recMap = Object.fromEntries(((S.status && S.status.economy_records) || []).map((r) => [r.slot, r]));
    const now = Math.floor(Date.now() / 1000);

    const head = el("div", "row-between");
    head.append(
      el("span", "label", "Provider & Account Slot"),
      el("span", "hint", isDraft ? "Shift+Click: parallel" : "Mid-thread handoff")
    );
    host.appendChild(head);

    const autoBtn = el("button", "pop-item" + (S.slot === "auto" && S.multiSlots.length < 2 ? " selected" : ""));
    const autoLeft = el("span", "row-tight");
    autoLeft.append(el("span", "dot ok"), el("span", "", "Auto Rotate"));
    autoBtn.append(autoLeft, el("span", "hint mono", "failover"));
    autoBtn.onclick = () => {
      S.slot = "auto";
      S.multiSlots = [];
      P.ctx.syncComposerUi();
      closePopover();
    };
    host.appendChild(autoBtn);

    for (const p of profiles) {
      const info = P.ctx.slotHealthInfo(p.slot, recMap, now);
      const inMulti = isDraft && S.multiSlots.includes(p.slot);
      const isSelected = inMulti || (S.multiSlots.length < 2 && S.slot === p.slot);
      const row = el("div", "row-tight");

      const btn = el("button", "pop-item flex-1" + (isSelected ? " selected" : ""));
      const left = el("span", "row-tight");
      if (isDraft) {
        const chk = Object.assign(document.createElement("input"), { type: "checkbox", checked: inMulti });
        chk.onclick = (e) => {
          e.stopPropagation();
          toggleMultiSlot(S, p.slot);
          renderProviderRefresh();
        };
        left.appendChild(chk);
      }
      left.append(el("span", `dot ${info.cls}`), el("span", "", friendlySlot(p.slot)));
      const rightTxt = info.blocked ? info.label.split("·")[1].trim() : (p.model || p.engine);
      btn.append(left, el("span", "hint mono", rightTxt));
      btn.onclick = (e) => {
        if (isDraft && e.shiftKey) {
          toggleMultiSlot(S, p.slot);
          renderProviderRefresh();
          return;
        }
        S.slot = p.slot;
        S.multiSlots = [];
        P.ctx.syncComposerUi();
        closePopover();
      };
      row.appendChild(btn);

      if (info.blocked) {
        const ub = el("button", "mini-btn", "Unblock");
        ub.title = (info.rec && info.rec.last_error) || "Clear quota cooldown / auth block";
        ub.onclick = async (e) => {
          e.stopPropagation();
          await P.ctx.unblockSlot(p.slot);
          renderProviderRefresh();
        };
        row.appendChild(ub);
      }
      host.appendChild(row);
    }

    host.appendChild(el("div", "pop-sep"));
    const modIn = Object.assign(el("input", "mono"), {
      value: S.model || "",
      placeholder: "Model override (e.g. o3, claude-sonnet-4-5)",
    });
    modIn.oninput = () => { S.model = modIn.value.trim(); P.ctx.syncComposerUi(); };

    const fbIn = Object.assign(el("input", "mono"), {
      value: S.fallback || "",
      placeholder: "Fallback slots (e.g. codex, claude)",
    });
    fbIn.oninput = () => { S.fallback = fbIn.value.trim(); };

    const cfgBtn = el("button", "mini-btn", "Configure accounts & config.toml...");
    cfgBtn.onclick = () => { closePopover(); openSlotsDrawer(); };
    host.append(modIn, fbIn, cfgBtn);
  }

  function toggleMultiSlot(S, slot) {
    if (!S.multiSlots.length && S.slot !== "auto") S.multiSlots = [S.slot];
    if (S.multiSlots.includes(slot)) S.multiSlots = S.multiSlots.filter((x) => x !== slot);
    else S.multiSlots.push(slot);
    if (S.multiSlots.length >= 2) S.draftMode = "share";
    else if (S.multiSlots.length === 1) S.slot = S.multiSlots[0];
    P.ctx.syncComposerUi();
  }

  function renderProviderRefresh() {
    const host = $("popoverHost");
    if (P.activeKind === "provider" && host && !host.hidden) {
      host.innerHTML = "";
      renderProviderPopover(host);
    }
  }

  // 2. Workspace Mode Popover: Local checkout vs Isolated Git Worktree
  function renderWorkspacePopover(host) {
    const S = P.ctx.getState();
    host.appendChild(el("span", "label", S.sessionId ? "Thread Workspace & Parallel Agents" : "New Thread Environment (Ctrl+Shift+X)"));

    if (!S.sessionId) {
      const mkOpt = (mode, title, desc) => {
        const b = el("button", "pop-item" + (S.draftMode === mode ? " selected" : ""));
        const col = el("div", "");
        col.append(el("div", "", title), el("div", "hint", desc));
        b.append(col, el("span", "badge", mode === "share" ? "git worktree" : "root"));
        b.onclick = () => {
          if (mode === "inherit" && S.multiSlots.length >= 2) S.multiSlots = [];
          S.draftMode = mode;
          P.ctx.syncComposerUi();
          closePopover();
        };
        return b;
      };
      host.append(
        mkOpt("inherit", "Local", "Work directly in current project checkout"),
        mkOpt("share", "New Worktree", "Isolated Git worktree + zero-copy dependency junctions")
      );
      const dirtyLbl = el("label", "chk-inline");
      const dirtyChk = Object.assign(document.createElement("input"), { type: "checkbox", checked: Boolean(S.draftIncludeDirty) });
      dirtyChk.onchange = () => { S.draftIncludeDirty = dirtyChk.checked; };
      dirtyLbl.append(dirtyChk, el("span", "", "Copy uncommitted local changes into Worktree"));
      host.appendChild(dirtyLbl);
      return;
    }

    const cur = P.ctx.currentMemberObj();
    const isShare = cur && cur.workspace_mode === "share";
    host.appendChild(el("div", "hint mono", isShare ? `Active @${cur.name}: Isolated Worktree (${cur.lease_id || "leased"})` : `Active @${S.member}: Local project checkout`));

    if (isShare) {
      const diffBtn = el("button", "pop-item selected");
      diffBtn.append(el("span", "", "Inspect Changes & Merge to Local"), el("span", "badge share", "Diff"));
      diffBtn.onclick = () => { closePopover(); P.ctx.openInspector("paneDiff"); };
      host.appendChild(diffBtn);
    }
    host.appendChild(el("div", "pop-sep"));
    appendParallelAgentCreator(host);
  }

  function appendParallelAgentCreator(host) {
    const S = P.ctx.getState();
    host.appendChild(el("span", "label", "Spawn Parallel Worktree Agent"));
    const row = el("div", "row-tight");
    const nameIn = Object.assign(el("input", "flex-1 mono"), { placeholder: "agent name (e.g. codex, reviewer)" });
    const modeSel = el("select", "compact-sel");
    modeSel.append(new Option("Worktree", "share"), new Option("Local", "inherit"));
    row.append(nameIn, modeSel);

    const dirtyLbl = el("label", "chk-inline");
    const dirtyChk = Object.assign(document.createElement("input"), { type: "checkbox", checked: false });
    dirtyLbl.append(dirtyChk, el("span", "", "Include uncommitted root changes"));

    const quickRow = el("div", "row-tight");
    ["codex", "claude", "agy", "pi"].forEach((eng) => {
      const existing = new Set(((S.detail && S.detail.session.members) || []).map((m) => m.name));
      if (!existing.has(eng)) {
        const qb = el("button", "mini-btn", `+ @${eng}`);
        qb.onclick = async () => {
          await P.ctx.addParallelMember(eng, modeSel.value, dirtyChk.checked, `${eng}:default`);
          closePopover();
        };
        quickRow.appendChild(qb);
      }
    });

    const addBtn = el("button", "primary", "Add Agent to Thread");
    addBtn.onclick = async () => {
      const name = nameIn.value.trim();
      if (!name) return;
      await P.ctx.addParallelMember(name, modeSel.value, dirtyChk.checked, null);
      closePopover();
    };
    host.append(quickRow, row, dirtyLbl, addBtn);
  }

  // 3. Reasoning Effort Popover
  function renderEffortPopover(host) {
    const S = P.ctx.getState();
    host.appendChild(el("span", "label", "Reasoning / Thinking Effort"));
    for (const [val, label] of Object.entries(EFFORT_LABELS)) {
      const b = el("button", "pop-item" + (S.thinking === val ? " selected" : ""));
      b.append(el("span", "", label), el("span", "hint mono", val || "cli default"));
      b.onclick = () => { S.thinking = val; P.ctx.syncComposerUi(); closePopover(); };
      host.appendChild(b);
    }
  }

  // 4. Context Popover: Portable Skills & --add-dir Reference Folders
  function renderContextPopover(host) {
    const S = P.ctx.getState();
    host.appendChild(el("span", "label", "Mount Portable Skill"));
    const skills = ((S.status && S.status.skills) || []).map((s) => (typeof s === "string" ? s : s.name)).filter(Boolean);

    const noneBtn = el("button", "pop-item" + (!S.skill ? " selected" : ""));
    noneBtn.append(el("span", "", "No skill mounted"), el("span", "hint mono", "clean"));
    noneBtn.onclick = () => { S.skill = ""; P.ctx.syncComposerUi(); closePopover(); };
    host.appendChild(noneBtn);

    for (const sk of skills) {
      const b = el("button", "pop-item" + (S.skill === sk ? " selected" : ""));
      b.append(el("span", "", sk), el("span", "badge", ".md"));
      b.onclick = () => { S.skill = sk; P.ctx.syncComposerUi(); closePopover(); };
      host.appendChild(b);
    }

    const editSk = el("button", "mini-btn", "Manage ~/.aperture/skills/*.md...");
    editSk.onclick = () => { closePopover(); openSkillsDrawer(); };
    host.append(editSk, el("div", "pop-sep"), el("span", "label", "Attach Reference Folder (--add-dir)"));

    const row = el("div", "row-tight");
    const dirIn = Object.assign(el("input", "flex-1 mono"), { placeholder: "D:\\Shared\\Docs or ../api-spec" });
    const btnMount = el("button", "primary", "Mount");
    const doMount = async () => {
      const d = dirIn.value.trim();
      if (!d) return;
      await P.ctx.attachExtraDir(d);
      closePopover();
    };
    btnMount.onclick = doMount;
    dirIn.addEventListener("keydown", (e) => { if (e.key === "Enter") doMount(); });
    row.append(dirIn, btnMount);
    host.appendChild(row);
  }

  // 5. Native Read-Only Git Project Folder Picker Modal (GET /api/fs/dirs)
  async function browseFsDir(targetPath) {
    const q = targetPath ? `?path=${encodeURIComponent(targetPath)}` : "";
    try {
      const res = await P.ctx.api(`/api/fs/dirs${q}`);
      P.fsCurrent = res.current || "";
      P.fsParent = res.parent != null ? res.parent : "";
      $("fsPathInput").value = P.fsCurrent;
      $("fsRepoBadge").textContent = res.is_git_repo ? "Git Repository" : "Directory";
      $("fsRepoBadge").className = "badge" + (res.is_git_repo ? " slot" : "");
      $("fsStatusHint").textContent = res.is_git_repo
        ? "Ready to open as Aperture project."
        : "Navigate into a folder containing .git (or paste path above).";

      const list = $("fsDirList");
      list.innerHTML = "";
      for (const entry of res.entries || []) {
        const row = el("button", "fs-row");
        row.append(
          el("span", "mono ellipsis", entry.name),
          entry.is_git_repo ? el("span", "badge slot", "git") : el("span", "hint", "dir")
        );
        row.onclick = () => browseFsDir(entry.path);
        list.appendChild(row);
      }
      if (!(res.entries || []).length) list.appendChild(el("div", "hint mono", "No subdirectories."));
    } catch (e) {
      $("fsStatusHint").textContent = e.message;
    }
  }

  function openProjectModal(initialPath) {
    closePopover();
    $("projectModal").hidden = false;
    browseFsDir(initialPath || "");
    $("fsPathInput").focus();
  }

  // 6. Slide-Over Studio Drawers: Providers (config.toml) & Portable Skills (skills/*.md)
  const formatEnvLines = (env) => Object.entries(env || {}).map(([k, v]) => `${k}=${v}`).join("\n");
  const parseEnvLines = (txt) => Object.fromEntries(
    (txt || "").split("\n").map((l) => { const i = l.indexOf("="); return i > 0 ? [l.slice(0, i).trim(), l.slice(i + 1).trim()] : null; }).filter(Boolean)
  );

  function renderProfileEditors() {
    const S = P.ctx.getState(), box = $("cfgProfilesList");
    box.innerHTML = "";
    S.cfgProfiles.forEach((p, idx) => {
      const card = el("div", "box"), r1 = el("div", "row-tight"), engSel = document.createElement("select");
      ["pi", "codex", "agy", "claude"].forEach((k) => engSel.appendChild(new Option(k, k, false, p.engine === k)));
      engSel.onchange = () => { p.engine = engSel.value; };
      const nameIn = Object.assign(el("input", "w-130"), { value: p.name || "default", placeholder: "profile" });
      nameIn.oninput = () => { p.name = nameIn.value.trim(); };
      const modIn = Object.assign(el("input", "flex-1"), { value: p.model || "", placeholder: "default model" });
      modIn.oninput = () => { p.model = modIn.value.trim() || null; };
      const rmBtn = el("button", "danger mini-btn", "Remove");
      rmBtn.onclick = () => { S.cfgProfiles.splice(idx, 1); renderProfileEditors(); };
      r1.append(engSel, nameIn, modIn, rmBtn);
      const binIn = Object.assign(el("input"), { value: p.binary || "", placeholder: "custom CLI binary path (optional)" });
      binIn.oninput = () => { p.binary = binIn.value.trim() || null; };
      const isoLbl = el("label", "chk-inline"), isoChk = Object.assign(document.createElement("input"), { type: "checkbox", checked: Boolean(p.isolated_home) });
      isoChk.onchange = () => { p.isolated_home = isoChk.checked; };
      isoLbl.append(isoChk, el("span", "", "isolated_home (dedicated account credentials)"));
      const envArea = Object.assign(el("textarea", "mono"), { rows: 2, placeholder: "KEY=value", value: formatEnvLines(p.extra_env) });
      envArea.oninput = () => { p.extra_env = parseEnvLines(envArea.value); };
      card.append(r1, binIn, isoLbl, envArea);
      box.appendChild(card);
    });
  }

  async function openSlotsDrawer() {
    closePopover();
    $("slotsDrawer").hidden = false;
    try {
      const cfg = await P.ctx.api("/api/config"), S = P.ctx.getState();
      $("cfgPathLabel").textContent = cfg.config_path || "~/.aperture/config.toml";
      $("cfgDefaultOrder").value = (cfg.default_order || []).join(", ");
      $("cfgTraceEnabled").checked = cfg.trace_enabled !== false;
      S.cfgProfiles = (cfg.profiles || []).map((p) => ({ ...p, extra_env: p.extra_env || {} }));
      renderProfileEditors();
      $("cfgStatusMsg").textContent = "Ready";
    } catch (e) { $("cfgStatusMsg").textContent = e.message; }
  }

  async function openSkillsDrawer(pickName) {
    closePopover();
    $("skillsDrawer").hidden = false;
    const S = P.ctx.getState();
    const names = ((await P.ctx.api("/api/skills")).skills || []).map((s) => (typeof s === "string" ? s : s.name)).filter(Boolean);
    const list = $("skillsDrawerList");
    list.innerHTML = "";
    for (const name of names) {
      const b = el("button", "sess-item" + (name === S.activeSkill ? " active" : ""));
      b.appendChild(el("span", "mono", `${name}.md`));
      b.onclick = () => loadSkillContent(name);
      list.appendChild(b);
    }
    const target = pickName || S.activeSkill || names[0];
    if (target && names.includes(target)) await loadSkillContent(target);
  }

  async function loadSkillContent(name) {
    P.ctx.getState().activeSkill = name;
    const d = await P.ctx.api(`/api/skills/${encodeURIComponent(name)}`);
    $("activeSkillTitle").textContent = `${d.name}.md`;
    $("activeSkillPath").textContent = d.path || "";
    $("skillContentEditor").value = d.content || "";
    $("skillStatusMsg").textContent = "";
    document.querySelectorAll("#skillsDrawerList .sess-item").forEach((b) => b.classList.toggle("active", b.textContent === `${name}.md`));
  }

  // 7. Trace & Economy Inspector Helpers
  function renderEconomyCards() {
    const S = P.ctx.getState(), box = $("economyCards");
    if (!box || !S.status) return;
    box.innerHTML = "";
    const recMap = Object.fromEntries((S.status.economy_records || []).map((r) => [r.slot, r])), now = Math.floor(Date.now() / 1000);
    for (const p of S.status.profiles || []) {
      const info = P.ctx.slotHealthInfo(p.slot, recMap, now), r = info.rec || {}, card = el("div", "card"), head = el("div", "card-head");
      head.append(el("span", "mono", p.slot), el("span", `badge ${info.blocked ? "share" : "slot"}`, info.label));
      card.append(head, el("div", "hint mono", `ok=${r.completed_turns || 0} · fail=${r.failed_turns || 0}`));
      if (r.last_error) card.appendChild(el("div", "hint red-txt mono", r.last_error));
      if (info.blocked) { const b = el("button", "mini-btn", `Unblock ${p.slot}`); b.onclick = () => P.ctx.unblockSlot(p.slot); card.appendChild(b); }
      box.appendChild(card);
    }
  }

  async function loadUsageTable() {
    const wrap = $("usageTableWrap");
    try {
      const entries = ((await P.ctx.api("/api/economy/usage?limit=40")).entries || []).slice().reverse();
      if (!entries.length) { wrap.innerHTML = '<div class="hint mono" style="padding:8px">No usage recorded yet.</div>'; return; }
      const tbl = el("table", "usage-tbl"), tb = document.createElement("tbody");
      tbl.innerHTML = "<thead><tr><th>Slot</th><th>Agent</th><th>Status</th><th>Time</th><th>Out</th></tr></thead>";
      for (const u of entries) { const tr = document.createElement("tr"); [u.slot, `@${u.member}`, u.status, `${u.duration_ms}ms`, `${u.output_chars}c`].forEach((v) => tr.appendChild(el("td", "", v))); tb.appendChild(tr); }
      tbl.appendChild(tb); wrap.innerHTML = ""; wrap.appendChild(tbl);
    } catch (e) { wrap.innerHTML = `<div class="hint mono" style="padding:8px">${e.message}</div>`; }
  }

  async function loadTrace() {
    const sid = P.ctx.getState().sessionId;
    if (!sid) { $("traceView").textContent = "Start or select a thread to inspect execution trace."; return; }
    try { $("traceView").textContent = (await P.ctx.api(`/api/sessions/${encodeURIComponent(sid)}/trace`)).formatted || "No trace events."; }
    catch (e) { $("traceView").textContent = e.message; }
  }

  window.AperturePopovers = {
    friendlySlot,
    effortLabel: (v) => EFFORT_LABELS[v || ""] || v,
    safeMemberFromSlot,
    renderMarkdown,
    renderEconomyCards,
    loadUsageTable,
    loadTrace,
    closePopover,
    openProjectModal,
    openSlotsDrawer,
    openSkillsDrawer,
    init(ctx) {
      P.ctx = ctx;
      $("btnProviderPill").onclick = (e) => { e.stopPropagation(); openPopover($("btnProviderPill"), "provider", renderProviderPopover); };
      $("btnWorkspacePill").onclick = (e) => { e.stopPropagation(); openPopover($("btnWorkspacePill"), "workspace", renderWorkspacePopover); };
      $("btnEffortPill").onclick = (e) => { e.stopPropagation(); openPopover($("btnEffortPill"), "effort", renderEffortPopover); };
      $("btnContextPill").onclick = (e) => { e.stopPropagation(); openPopover($("btnContextPill"), "context", renderContextPopover); };
      $("btnSpawnAgent").onclick = (e) => { e.stopPropagation(); openPopover($("btnSpawnAgent"), "spawn", appendParallelAgentCreator); };

      $("popoverHost").addEventListener("click", (e) => e.stopPropagation());
      document.addEventListener("click", () => { if (P.activeKind) closePopover(); });

      $("btnCloseProjectModal").onclick = () => { $("projectModal").hidden = true; };
      $("projectModal").addEventListener("click", (e) => { if (e.target === $("projectModal")) $("projectModal").hidden = true; });
      $("btnFsUp").onclick = () => browseFsDir(P.fsParent || "");
      $("btnFsGo").onclick = () => browseFsDir($("fsPathInput").value.trim());
      $("fsPathInput").addEventListener("keydown", (e) => { if (e.key === "Enter") browseFsDir($("fsPathInput").value.trim()); });
      $("btnConfirmProject").onclick = () => {
        const chosen = $("fsPathInput").value.trim() || P.fsCurrent;
        if (!chosen) return;
        $("projectModal").hidden = true;
        P.ctx.selectProjectForDraft(chosen);
      };

      $("btnOpenSlots").onclick = openSlotsDrawer;
      $("btnAddProfile").onclick = () => { ctx.getState().cfgProfiles.push({ name: "acct-2", engine: "codex", binary: null, model: null, isolated_home: true, extra_env: {} }); renderProfileEditors(); };
      $("btnSaveConfig").onclick = async () => {
        const default_order = $("cfgDefaultOrder").value.split(",").map((s) => s.trim()).filter(Boolean);
        const profiles = ctx.getState().cfgProfiles.map((p) => ({ name: p.name || "default", engine: p.engine || "pi", binary: p.binary || null, model: p.model || null, isolated_home: Boolean(p.isolated_home), extra_env: p.extra_env || {} }));
        try { const r = await ctx.api("/api/config", { method: "PUT", body: { default_order, trace_enabled: $("cfgTraceEnabled").checked, profiles } }); $("cfgStatusMsg").textContent = `Hot-reloaded ${r.profiles_count || profiles.length} profile(s)`; await ctx.reloadStatus(); }
        catch (e) { $("cfgStatusMsg").textContent = e.message; }
      };

      $("btnOpenSkills").onclick = () => openSkillsDrawer();
      $("btnCreateSkill").onclick = () => { const n = $("newSkillName").value.trim(); if (!n) return; ctx.getState().activeSkill = n; $("newSkillName").value = ""; $("activeSkillTitle").textContent = `${n}.md (new)`; $("skillContentEditor").value = `---\nname: ${n}\n---\n\n`; $("skillContentEditor").focus(); };
      $("btnSaveSkill").onclick = async () => { const sk = ctx.getState().activeSkill; if (!sk) return; try { await ctx.api(`/api/skills/${encodeURIComponent(sk)}`, { method: "PUT", body: { content: $("skillContentEditor").value } }); $("skillStatusMsg").textContent = "Saved"; await Promise.all([ctx.reloadStatus(), openSkillsDrawer(sk)]); } catch (e) { $("skillStatusMsg").textContent = e.message; } };
      $("btnDeleteSkill").onclick = async () => { const sk = ctx.getState().activeSkill; if (!sk) return; try { await ctx.api(`/api/skills/${encodeURIComponent(sk)}`, { method: "DELETE" }); ctx.getState().activeSkill = null; $("skillContentEditor").value = ""; $("skillStatusMsg").textContent = "Deleted"; await Promise.all([ctx.reloadStatus(), openSkillsDrawer()]); } catch (e) { $("skillStatusMsg").textContent = e.message; } };

      document.querySelectorAll("[data-close-drawer]").forEach((b) => { b.onclick = () => { $(b.dataset.closeDrawer).hidden = true; }; });
      ["slotsDrawer", "skillsDrawer"].forEach((id) => $(id).addEventListener("click", (e) => { if (e.target === $(id)) $(id).hidden = true; }));
    },
  };
})();
