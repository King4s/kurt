(() => {
  const API_BASE = (window.KURT_API_BASE || "/api/agent").replace(/\/$/, "");
  const IS_OIDC_PROXY = API_BASE !== "/api/agent";
  const KEY_STORAGE = "kurt_deck_api_key";

  const state = {
    key: sessionStorage.getItem(KEY_STORAGE) || "",
    telemetry: null,
    audit: null,
    candidates: [],
    lastBriefMd: "",
    projects: [],
    refreshTimer: null,
  };

  const $ = (id) => document.getElementById(id);
  const esc = (s) =>
    String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

  function toast(msg, isError = false) {
    const el = $("toast");
    el.textContent = msg;
    el.style.borderColor = isError ? "#ff6b7a" : "#38e8ff";
    el.hidden = false;
    clearTimeout(toast._t);
    toast._t = setTimeout(() => { el.hidden = true; }, 3200);
  }

  function showError(msg) {
    const el = $("error-banner");
    if (!msg) { el.hidden = true; el.textContent = ""; return; }
    el.textContent = msg;
    el.hidden = false;
  }

  async function api(path, opts = {}) {
    const headers = { "Content-Type": "application/json", ...(opts.headers || {}) };
    if (!IS_OIDC_PROXY && state.key) {
      headers["x-api-key"] = state.key;
    }
    const res = await fetch(`${API_BASE}${path}`, {
      credentials: IS_OIDC_PROXY ? "same-origin" : "omit",
      ...opts,
      headers,
    });
    if (res.status === 401 && !IS_OIDC_PROXY) {
      openAuthDialog();
      throw new Error("Authentication required — enter a valid Kurt API key.");
    }
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      throw new Error(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  function openAuthDialog() {
    if (IS_OIDC_PROXY) return;
    $("api-key-input").value = state.key;
    $("auth-dialog").showModal();
  }

  function renderTelemetry(t) {
    state.telemetry = t;
    $("status-dot").classList.remove("degraded");
    $("status-meta").textContent = `ONLINE · ${t.scope.toUpperCase()} · ${new Date(t.generated_at).toLocaleTimeString()}`;
    $("core-version").textContent = `v${t.version}`;
    $("stat-docs").textContent = Number(t.documents.doc_count).toLocaleString();
    $("stat-chunks").textContent = Number(t.documents.chunk_count).toLocaleString();
    $("stat-vcs").textContent = `${t.fang_cert.proved_vcs} (${t.fang_cert.kernels}k)`;
    $("stat-ingest").textContent = t.auto_ingest.enabled
      ? (t.auto_ingest.running ? "RUNNING" : `ON · ${t.auto_ingest.interval_mins}m`)
      : "OFF";
    const vFresh = Number(t.facts.verified_fresh_total || 0);
    const vPct = t.facts.verified_pct == null ? 0 : t.facts.verified_pct;
    const msCount = Number(t.facts.mis_scoped_total || 0);
    $("stat-verified").textContent = `${vPct}% (${vFresh})`;
    const msEl = $("stat-misscoped");
    msEl.textContent = String(msCount);
    msEl.style.color = msCount > 0 ? "#ffbe55" : "#4dffb8";
    $("kpi-runs").textContent = t.auto_ingest.runs;
    $("kpi-skipped").textContent = t.auto_ingest.skipped_ticks;
    $("kpi-pending").textContent = t.facts.pending_reconcile_count;

    window.KurtCharts.renderAiCoreHud($("chart-ai-core"), {
      healthy: true,
      label: `VCS ${t.fang_cert.proved_vcs} // ${t.fang_cert.engine.toUpperCase()}`,
    });
    window.KurtCharts.renderRadialGauge($("gauge-fresh"), t.facts.fresh_pct, "#38e8ff");
    $("gauge-fresh-sub").textContent = `${t.facts.fresh_total}/${t.facts.active_total}`;
    window.KurtCharts.renderRadialGauge($("gauge-embed"), t.documents.embed_pct, "#4dffb8");
    $("gauge-embed-sub").textContent = `${t.documents.embedded_count}/${t.documents.chunk_count}`;
    window.KurtCharts.renderRadialGauge($("gauge-cache"), t.embed_cache.hit_rate_pct, "#9bf3ff");
    $("gauge-cache-sub").textContent = `${t.embed_cache.hits}h / ${t.embed_cache.misses}m`;
    const candCount = Number(t.brain.candidates || 0);
    window.KurtCharts.renderRadialGauge($("gauge-cand"), Math.min(100, candCount * 10), "#ffbe55", String(candCount));
    $("gauge-cand-sub").textContent = `${t.brain.verified} verified`;
    $("badge-candidates").textContent = String(candCount);

    window.KurtCharts.renderHorizontalBars($("chart-projects"), t.facts.stale_by_project);
    window.KurtCharts.renderLayeredAreaChart($("chart-throughput"), t.queries.daily);
    window.KurtCharts.renderBarHistogram($("chart-volume-hist"), t.queries.daily, "total", "#38e8ff", "");
    window.KurtCharts.renderBarHistogram($("chart-latency"), t.queries.daily, "p95_ms", "#9bf3ff", "ms");
    window.KurtCharts.renderBarHistogram($("chart-ingest-wave"), t.queries.daily, "avg_ms", "#4dffb8", "ms");
    window.KurtCharts.renderSegmentedPie($("chart-pie"), t.documents.categories);

    renderFeed(t.queries.recent);
  }

  function renderFeed(rows) {
    const tb = $("feed-tbody");
    if (!rows || !rows.length) {
      tb.innerHTML = `<tr><td colspan="7" class="empty-state">No recent queries logged</td></tr>`;
      return;
    }
    tb.innerHTML = rows.map((r) => `
      <tr>
        <td>${esc(new Date(r.created_at).toLocaleTimeString())}</td>
        <td><span class="tag">${esc(r.endpoint)}</span></td>
        <td>${esc(r.project || "—")}</td>
        <td title="${esc(r.question)}">${esc(r.question)}</td>
        <td>${r.result_count}</td>
        <td>${r.top_score == null ? "—" : Number(r.top_score).toFixed(3)}</td>
        <td>${r.duration_ms == null ? "—" : `${r.duration_ms} ms`}</td>
      </tr>`).join("");
  }

  function renderTriage() {
    const data = state.audit;
    if (!data) return;
    const filter = ($("triage-filter").value || "").trim().toLowerCase();
    const stale = (data.oldest_stale || []).filter((f) =>
      !filter || `${f.subject || ""} ${f.project || ""} ${f.statement || ""}`.toLowerCase().includes(filter)
    );
    const dups = (data.duplicate_subjects || []).filter((g) =>
      !filter || `${g.subject || ""} ${g.project || ""}`.toLowerCase().includes(filter)
    );
    const misScoped = (data.mis_scoped || []).filter((f) =>
      !filter || `${f.subject || ""} ${f.project || ""} ${f.suggested_project || ""} ${f.statement || ""}`.toLowerCase().includes(filter)
    );
    const misTotal = Number(data.summary?.mis_scoped_total || 0);
    $("badge-triage").textContent = String((data.summary?.stale_total || 0) + (data.duplicate_subjects?.length || 0) + misTotal);

    const misBox = $("triage-misscoped-list");
    if (misBox) {
      if (!misScoped.length) {
        misBox.innerHTML = `<div class="empty-state">No mis-scoped facts detected</div>`;
      } else {
        misBox.innerHTML = misScoped.map((f) => `
          <article class="item-card is-dup" data-fact-id="${f.id}">
            <div class="item-meta">
              <span class="tag tag-dup">#${f.id}</span>
              <span>${esc(f.subject || "(no subject)")}</span>
              <span>${esc(f.project || "(global)")} → <strong>${esc(f.suggested_project)}</strong></span>
              <span class="tag">${esc(f.reason)}</span>
            </div>
            <p class="item-body">${esc(f.statement)}</p>
            <div class="item-actions">
              <button type="button" class="hud-btn hud-btn-sm hud-btn-warn" data-move-id="${f.id}" data-move-project="${esc(f.suggested_project)}">MOVE → ${esc(f.suggested_project)}</button>
            </div>
          </article>`).join("");
      }
    }

    const staleBox = $("triage-stale-list");
    if (!stale.length) {
      staleBox.innerHTML = `<div class="empty-state">No stale facts matching filter</div>`;
    } else {
      staleBox.innerHTML = stale.map((f) => {
        const va = String(f.verified_against || "");
        const isObj = /^(file|db|api|container)(:|$)/.test(va);
        return `
        <article class="item-card is-stale" data-fact-id="${f.id}">
          <div class="item-meta">
            <span class="tag tag-stale">#${f.id} · ${f.age_days}d</span>
            <span>${esc(f.subject || "(no subject)")}</span>
            <span>${esc(f.project || "(global)")}</span>
            <span class="tag ${isObj ? "tag-ok" : "tag-stale"}">${esc(va)}</span>
          </div>
          <p class="item-body">${esc(f.statement)}</p>
          <div class="item-actions">
            <button type="button" class="hud-btn hud-btn-sm" data-action="verify" data-id="${f.id}">VERIFY</button>
            <button type="button" class="hud-btn hud-btn-sm hud-btn-danger" data-action="retract" data-id="${f.id}">RETRACT</button>
          </div>
        </article>`;
      }).join("");
    }

    const dupBox = $("triage-dup-list");
    if (!dups.length) {
      dupBox.innerHTML = `<div class="empty-state">No duplicate active subjects</div>`;
    } else {
      dupBox.innerHTML = dups.map((g) => `
        <article class="item-card is-dup">
          <div class="item-meta">
            <span class="tag tag-dup">${g.count}×</span>
            <span>${esc(g.project)}</span>
          </div>
          <p class="item-body"><strong>${esc(g.subject)}</strong><br>IDs: ${esc((g.fact_ids || []).map((i) => `#${i}`).join(", "))}</p>
        </article>`).join("");
    }
  }

  function renderCandidates() {
    const box = $("candidates-list");
    if (!state.candidates.length) {
      box.innerHTML = `<div class="empty-state">No pending candidates — run Digest above or finish a session with a summary</div>`;
      return;
    }
    box.innerHTML = state.candidates.map((c) => `
      <article class="item-card">
        <div class="item-meta">
          <span class="tag">#${c.id}</span>
          <span>${esc(c.subject || "(no subject)")}</span>
          <span>${esc(c.project || "(private)")}</span>
          <span>${esc(c.source_ref || c.evidence_ref || "digest")}</span>
        </div>
        <p class="item-body">${esc(c.claim)}</p>
        <div class="item-actions">
          <button type="button" class="hud-btn hud-btn-sm" data-cand="promote" data-id="${c.id}" data-subj="${esc(c.subject || "")}">PROMOTE TO FACT</button>
          <button type="button" class="hud-btn hud-btn-sm hud-btn-danger" data-cand="reject" data-id="${c.id}">REJECT</button>
        </div>
      </article>`).join("");
  }

  function renderDecisions(d) {
    state.lastBriefMd = d.brief_markdown || "";
    const box = $("decisions-list");
    const items = d.decisions || [];
    if (!items.length) {
      box.innerHTML = `<div class="empty-state">No matching decisions found</div>`;
      return;
    }
    box.innerHTML = items.map((x) => {
      const rep = (x.supersedes || []).map((p) => `#${p.id}`).join(", ");
      return `
        <article class="item-card ${x.stale ? "is-stale" : ""}">
          <div class="item-meta">
            <span class="tag">v${x.version}</span>
            <span class="tag ${x.stale ? "tag-stale" : "tag-ok"}">${x.stale ? "STALE" : "ACTIVE"}</span>
            <span>#${x.id} · ${esc((x.observed_at || "").slice(0, 10))}</span>
            <span>${esc(x.subject || "(no subject)")}</span>
            ${rep ? `<span class="tag">replaces ${esc(rep)}</span>` : ""}
          </div>
          <p class="item-body">${esc(x.statement)}</p>
          <div class="item-meta" style="margin-top:0.35rem;margin-bottom:0">source: ${esc(x.source_path || x.verified_against || "manual")}</div>
        </article>`;
    }).join("");
  }

  async function loadProjects() {
    try {
      const data = await api("/projects");
      const names = (data.projects || []).map((p) => p.name).filter(Boolean).sort();
      state.projects = names;
      for (const selId of ["decisions-project", "digest-project", "search-project"]) {
        const sel = $(selId);
        const first = sel.options[0].textContent;
        sel.innerHTML = `<option value="">${esc(first)}</option>` + names.map((n) => `<option value="${esc(n)}">${esc(n)}</option>`).join("");
      }
    } catch { /* non-fatal */ }
  }

  async function loadAudit() {
    const data = await api("/facts/audit", { method: "POST", body: JSON.stringify({ stale_days: 30, limit: 30 }) });
    state.audit = data;
    renderTriage();
  }

  async function loadCandidates() {
    try {
      const data = await api("/brain/candidates", { method: "POST", body: JSON.stringify({ status: "candidate", limit: 30 }) });
      state.candidates = data.candidates || [];
      $("badge-candidates").textContent = String(state.candidates.length);
      renderCandidates();
    } catch { /* non-admin key cannot list admin candidates */ }
  }

  async function loadDecisions() {
    const topic = $("decisions-topic").value.trim();
    const project = $("decisions-project").value;
    const body = { limit: 15 };
    if (topic) body.topic = topic;
    if (project) body.project = project;
    const data = await api("/decisions", { method: "POST", body: JSON.stringify(body) });
    renderDecisions(data);
  }

  async function syncAll() {
    try {
      const t = await api("/telemetry");
      showError("");
      renderTelemetry(t);
      await Promise.allSettled([loadAudit(), loadCandidates()]);
    } catch (e) {
      $("status-dot").classList.add("degraded");
      $("status-meta").textContent = "OFFLINE / AUTH REQUIRED";
      showError(e.message);
    }
  }

  function setupTabs() {
    const tabs = Array.from(document.querySelectorAll('[role="tab"]'));
    const activate = (tab) => {
      for (const t of tabs) {
        const sel = t === tab;
        t.setAttribute("aria-selected", String(sel));
        $(`panel-${t.dataset.tab}`).hidden = !sel;
      }
      if (tab.dataset.tab === "decisions" && !$("decisions-list").innerHTML) loadDecisions().catch((e) => toast(e.message, true));
      if (tab.dataset.tab === "candidates") loadCandidates();
    };
    tabs.forEach((tab, idx) => {
      tab.addEventListener("click", () => activate(tab));
      tab.addEventListener("keydown", (e) => {
        if (e.key === "ArrowRight") { e.preventDefault(); tabs[(idx + 1) % tabs.length].focus(); activate(tabs[(idx + 1) % tabs.length]); }
        if (e.key === "ArrowLeft") { e.preventDefault(); tabs[(idx - 1 + tabs.length) % tabs.length].focus(); activate(tabs[(idx - 1 + tabs.length) % tabs.length]); }
      });
    });
  }

  function bindEvents() {
    if (IS_OIDC_PROXY) $("btn-auth").hidden = true;
    $("btn-sync").addEventListener("click", () => syncAll().then(() => toast("Telemetry synced")));
    $("btn-auth").addEventListener("click", openAuthDialog);
    $("btn-auth-cancel").addEventListener("click", () => $("auth-dialog").close());
    $("auth-form").addEventListener("submit", (e) => {
      e.preventDefault();
      state.key = $("api-key-input").value.trim();
      sessionStorage.setItem(KEY_STORAGE, state.key);
      $("auth-dialog").close();
      loadProjects();
      syncAll();
    });
    $("auto-refresh-toggle").addEventListener("change", (e) => {
      clearInterval(state.refreshTimer);
      if (e.target.checked) state.refreshTimer = setInterval(syncAll, 30_000);
    });
    $("triage-filter").addEventListener("input", renderTriage);
    $("btn-triage-reload").addEventListener("click", () => loadAudit().then(() => toast("Audit reloaded")));
    $("btn-cand-reload").addEventListener("click", () => loadCandidates().then(() => toast("Candidates reloaded")));

    $("triage-misscoped-list")?.addEventListener("click", async (e) => {
      const btn = e.target.closest("button[data-move-id]");
      if (!btn) return;
      const id = Number(btn.dataset.moveId);
      const project = btn.dataset.moveProject;
      try {
        await api(`/facts/${id}/move`, { method: "POST", body: JSON.stringify({ project, agent: "kurt-hud" }) });
        toast(`Fact #${id} moved to ${project}`);
        await syncAll();
      } catch (err) { toast(err.message, true); }
    });

    $("triage-stale-list").addEventListener("click", async (e) => {
      const btn = e.target.closest("button[data-action]");
      if (!btn) return;
      const id = Number(btn.dataset.id);
      try {
        if (btn.dataset.action === "verify") {
          await api(`/facts/${id}/verify`, { method: "POST", body: JSON.stringify({ agent: "kurt-hud" }) });
          toast(`Fact #${id} verified`);
        } else {
          const reason = prompt(`Retract fact #${id}? Optional reason:`, "stale / obsolete");
          if (reason === null) return;
          await api(`/facts/${id}/retract`, { method: "POST", body: JSON.stringify({ reason, agent: "kurt-hud" }) });
          toast(`Fact #${id} retracted`);
        }
        await syncAll();
      } catch (err) { toast(err.message, true); }
    });

    for (const [id, dry] of [["btn-reconcile-dry", true], ["btn-reconcile-apply", false]]) {
      $(id).addEventListener("click", async () => {
        try {
          const out = await api("/observe/reconcile-pending", { method: "POST", body: JSON.stringify({ limit: 15, dry_run: dry }) });
          const box = $("reconcile-output");
          box.hidden = false;
          box.textContent = `${dry ? "DRY-RUN" : "APPLIED"}: processed=${out.processed} · kept=${out.kept.length} · deduped=${out.deduped.length} · superseded=${out.superseded.length} · failed_open=${out.failed_open.length}`;
          if (!dry) await syncAll();
        } catch (err) { toast(err.message, true); }
      });
    }

    $("decisions-form").addEventListener("submit", (e) => { e.preventDefault(); loadDecisions().catch((err) => toast(err.message, true)); });
    $("btn-copy-brief").addEventListener("click", async () => {
      if (!state.lastBriefMd) return toast("Load a brief first", true);
      await navigator.clipboard.writeText(state.lastBriefMd);
      toast("Decision brief copied");
    });

    $("digest-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const text = $("digest-text").value.trim();
      if (!text) return toast("Paste text to digest", true);
      const body = { text, max_candidates: 3 };
      const project = $("digest-project").value;
      if (project) body.project = project;
      try {
        const res = await api("/digest", { method: "POST", body: JSON.stringify(body) });
        toast(`Extracted ${res.extracted} · captured ${res.captured} (${res.skipped_duplicate} dup)`);
        $("digest-text").value = "";
        await syncAll();
      } catch (err) { toast(err.message, true); }
    });

    $("candidates-list").addEventListener("click", async (e) => {
      const btn = e.target.closest("button[data-cand]");
      if (!btn) return;
      const id = Number(btn.dataset.id);
      try {
        if (btn.dataset.cand === "promote") {
          await api("/brain/promote", { method: "POST", body: JSON.stringify({ id, agent: "kurt-hud" }) });
          toast(`Candidate #${id} promoted to verified fact`);
        } else {
          await api("/brain/reject", { method: "POST", body: JSON.stringify({ id }) });
          toast(`Candidate #${id} rejected`);
        }
        await syncAll();
      } catch (err) { toast(err.message, true); }
    });

    $("search-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const query = $("search-query").value.trim();
      const project = $("search-project").value;
      const fast = $("search-fast").checked;
      const dedup = $("search-dedup").checked;
      const body = { query, limit: 12, fast, dedup_by_doc: dedup };
      if (project) body.project = project;
      const t0 = performance.now();
      try {
        const data = await api("/knowledge/search", { method: "POST", body: JSON.stringify(body) });
        const ms = (performance.now() - t0).toFixed(1);
        const results = data.results || [];
        $("search-meta").textContent = `${results.length} results (total ${data.total}) in ${ms} ms · fast=${fast} · dedup=${dedup}`;
        const maxScore = Math.max(0.001, ...results.map((r) => Number(r.hybrid_score || r.keyword_score || 0)));
        $("search-results").innerHTML = results.length
          ? results.map((r) => {
              const s = Number(r.hybrid_score || r.keyword_score || 0);
              const pct = Math.min(100, (s / maxScore) * 100);
              return `<article class="item-card"><div class="item-meta"><span class="tag">${s.toFixed(3)}</span><span>${esc(r.document?.source_path || "")}</span></div><p class="item-body">${esc((r.chunk_text || "").slice(0, 320))}</p><div class="score-bar"><span style="width:${pct.toFixed(1)}%"></span></div></article>`;
            }).join("")
          : `<div class="empty-state">No matches found</div>`;
      } catch (err) { toast(err.message, true); }
    });
  }

  function init() {
    window.KurtCharts.renderAiCoreHud($("chart-ai-core"), { healthy: true, label: "AWAITING TELEMETRY" });
    setupTabs();
    bindEvents();
    if (!IS_OIDC_PROXY && !state.key) {
      openAuthDialog();
      return;
    }
    loadProjects();
    syncAll();
    state.refreshTimer = setInterval(syncAll, 30_000);
  }

  document.addEventListener("DOMContentLoaded", init);
})();
