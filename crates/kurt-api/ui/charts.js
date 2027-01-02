// Pure SVG sci-fi HUD renderers for Kurt Command Deck (zero external deps).
window.KurtCharts = (() => {
  const NS = "http://www.w3.org/2000/svg";
  const esc = (s) =>
    String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

  function arcPath(cx, cy, r, startDeg, endDeg) {
    const rad = (d) => ((d - 90) * Math.PI) / 180;
    const x1 = cx + r * Math.cos(rad(startDeg));
    const y1 = cy + r * Math.sin(rad(startDeg));
    const x2 = cx + r * Math.cos(rad(endDeg));
    const y2 = cy + r * Math.sin(rad(endDeg));
    const large = endDeg - startDeg > 180 ? 1 : 0;
    return `M ${x1.toFixed(2)} ${y1.toFixed(2)} A ${r} ${r} 0 ${large} 1 ${x2.toFixed(2)} ${y2.toFixed(2)}`;
  }

  function renderAiCoreHud(container, opts) {
    if (!container) return;
    const healthy = opts?.healthy !== false;
    const accent = healthy ? "#38e8ff" : "#ff6b7a";
    const pinsTop = Array.from({ length: 6 }, (_, i) => `<rect x="${96 + i * 8}" y="86" width="3" height="8" fill="${accent}" opacity="0.9"/>`).join("");
    const pinsBot = Array.from({ length: 6 }, (_, i) => `<rect x="${96 + i * 8}" y="146" width="3" height="8" fill="${accent}" opacity="0.9"/>`).join("");
    const pinsLeft = Array.from({ length: 6 }, (_, i) => `<rect x="86" y="${96 + i * 8}" width="8" height="3" fill="${accent}" opacity="0.9"/>`).join("");
    const pinsRight = Array.from({ length: 6 }, (_, i) => `<rect x="146" y="${96 + i * 8}" width="8" height="3" fill="${accent}" opacity="0.9"/>`).join("");
    const ticks = Array.from({ length: 24 }, (_, i) => {
      const a = (i * 15 * Math.PI) / 180;
      const x1 = 120 + Math.cos(a) * 90;
      const y1 = 120 + Math.sin(a) * 90;
      const x2 = 120 + Math.cos(a) * (i % 3 === 0 ? 100 : 95);
      const y2 = 120 + Math.sin(a) * (i % 3 === 0 ? 100 : 95);
      return `<line x1="${x1.toFixed(1)}" y1="${y1.toFixed(1)}" x2="${x2.toFixed(1)}" y2="${y2.toFixed(1)}" stroke="${accent}" stroke-width="${i % 3 === 0 ? 2 : 1}" opacity="${i % 3 === 0 ? 0.85 : 0.35}"/>`;
    }).join("");

    container.innerHTML = `
      <svg viewBox="0 0 240 240" width="220" height="220" role="img" aria-label="Kurt AI core status">
        <defs>
          <filter id="glow-core" x="-40%" y="-40%" width="180%" height="180%">
            <feGaussianBlur stdDeviation="3" result="b"/>
            <feMerge><feMergeNode in="b"/><feMergeNode in="SourceGraphic"/></feMerge>
          </filter>
        </defs>
        <circle cx="120" cy="120" r="108" fill="none" stroke="rgba(56,232,255,0.12)" stroke-width="1"/>
        <g>${ticks}</g>
        <g class="radar-spin" filter="url(#glow-core)">
          <path d="${arcPath(120, 120, 82, 0, 96)}" fill="none" stroke="${accent}" stroke-width="5" stroke-linecap="butt"/>
          <path d="${arcPath(120, 120, 82, 118, 224)}" fill="none" stroke="${accent}" stroke-width="5" opacity="0.72"/>
          <path d="${arcPath(120, 120, 82, 248, 332)}" fill="none" stroke="#9bf3ff" stroke-width="3" opacity="0.88"/>
        </g>
        <g class="radar-spin-rev">
          <path d="${arcPath(120, 120, 66, 20, 145)}" fill="none" stroke="${accent}" stroke-width="2" stroke-dasharray="6 5" opacity="0.7"/>
          <path d="${arcPath(120, 120, 66, 190, 325)}" fill="none" stroke="#9bf3ff" stroke-width="2" stroke-dasharray="10 4" opacity="0.6"/>
        </g>
        <rect x="94" y="94" width="52" height="52" rx="5" fill="#061726" stroke="${accent}" stroke-width="2" filter="url(#glow-core)"/>
        ${pinsTop}${pinsBot}${pinsLeft}${pinsRight}
        <text x="120" y="128" text-anchor="middle" fill="#dffaff" font-family="ui-monospace,Consolas,monospace" font-size="25" font-weight="700" letter-spacing="2">Ai</text>
        <text x="120" y="218" text-anchor="middle" fill="${accent}" font-family="ui-monospace,Consolas,monospace" font-size="9" letter-spacing="2">${esc(opts?.label || "KURT CORE ONLINE")}</text>
      </svg>`;
  }

  function renderRadialGauge(container, pct, color = "#38e8ff", displayText) {
    if (!container) return;
    const clamped = Math.max(0, Math.min(100, Number(pct) || 0));
    const end = clamped <= 0.1 ? 0.5 : (clamped / 100) * 359.5;
    const label = displayText ?? `${Math.round(clamped)}%`;
    container.innerHTML = `
      <svg viewBox="0 0 110 110" role="img" aria-label="${esc(label)}">
        <circle cx="55" cy="55" r="46" fill="none" stroke="rgba(56,232,255,0.12)" stroke-width="2"/>
        <circle cx="55" cy="55" r="38" fill="none" stroke="rgba(56,232,255,0.14)" stroke-width="7"/>
        <path d="${arcPath(55, 55, 38, 0, end)}" fill="none" stroke="${color}" stroke-width="7" stroke-linecap="butt" style="filter:drop-shadow(0 0 4px ${color})"/>
        <circle cx="55" cy="55" r="27" fill="rgba(4,16,28,0.85)" stroke="rgba(155,243,255,0.28)" stroke-width="1"/>
        <text x="55" y="59" text-anchor="middle" fill="#dffaff" font-family="ui-monospace,Consolas,monospace" font-size="16" font-weight="700">${esc(label)}</text>
      </svg>`;
  }

  function renderLayeredAreaChart(container, daily) {
    if (!container) return;
    const rows = Array.isArray(daily) && daily.length ? daily : [];
    if (!rows.length) {
      container.innerHTML = `<div class="empty-state">No query telemetry recorded yet</div>`;
      return;
    }
    const w = 620, h = 165, padL = 34, padR = 14, padT = 14, padB = 26;
    const innerW = w - padL - padR, innerH = h - padT - padB;
    const maxVal = Math.max(4, ...rows.map((r) => Number(r.total || 0)));
    const xAt = (i) => padL + (rows.length === 1 ? innerW / 2 : (i / (rows.length - 1)) * innerW);
    const yAt = (v) => padT + innerH - (Math.max(0, v) / maxVal) * innerH;

    const totalPts = rows.map((r, i) => `${xAt(i).toFixed(1)},${yAt(r.total).toFixed(1)}`);
    const searchPts = rows.map((r, i) => `${xAt(i).toFixed(1)},${yAt(r.search_count).toFixed(1)}`);
    const baseRight = `${xAt(rows.length - 1).toFixed(1)},${(padT + innerH).toFixed(1)}`;
    const baseLeft = `${xAt(0).toFixed(1)},${(padT + innerH).toFixed(1)}`;
    const grid = [0, 0.5, 1].map((t) => {
      const y = padT + innerH * (1 - t);
      return `<line x1="${padL}" y1="${y.toFixed(1)}" x2="${w - padR}" y2="${y.toFixed(1)}" stroke="rgba(56,232,255,0.12)" stroke-dasharray="3 4"/><text x="${padL - 6}" y="${(y + 3).toFixed(1)}" text-anchor="end" fill="#7ab0c2" font-family="ui-monospace,monospace" font-size="9">${Math.round(maxVal * t)}</text>`;
    }).join("");
    const labels = rows.filter((_, i) => i === 0 || i === rows.length - 1 || i % 3 === 0).map((r) => {
      const i = rows.indexOf(r);
      return `<text x="${xAt(i).toFixed(1)}" y="${h - 8}" text-anchor="middle" fill="#7ab0c2" font-family="ui-monospace,monospace" font-size="9">${esc((r.day || "").slice(5))}</text>`;
    }).join("");
    const dots = rows.map((r, i) => `<circle cx="${xAt(i).toFixed(1)}" cy="${yAt(r.total).toFixed(1)}" r="2.6" fill="#dffaff"><title>${esc(r.day)}: ${r.total} total (${r.search_count} search / ${r.query_count} query)</title></circle>`).join("");

    container.innerHTML = `
      <svg viewBox="0 0 ${w} ${h}" width="100%" height="100%" preserveAspectRatio="xMidYMid meet">
        <defs>
          <linearGradient id="area-tot" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#38e8ff" stop-opacity="0.45"/>
            <stop offset="100%" stop-color="#38e8ff" stop-opacity="0.02"/>
          </linearGradient>
          <linearGradient id="area-srch" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#9bf3ff" stop-opacity="0.28"/>
            <stop offset="100%" stop-color="#0e4f68" stop-opacity="0.04"/>
          </linearGradient>
        </defs>
        ${grid}
        <polygon points="${baseLeft} ${totalPts.join(" ")} ${baseRight}" fill="url(#area-tot)"/>
        <polyline points="${totalPts.join(" ")}" fill="none" stroke="#38e8ff" stroke-width="2" style="filter:drop-shadow(0 0 4px #38e8ff)"/>
        <polygon points="${baseLeft} ${searchPts.join(" ")} ${baseRight}" fill="url(#area-srch)"/>
        <polyline points="${searchPts.join(" ")}" fill="none" stroke="#9bf3ff" stroke-width="1.3" opacity="0.8"/>
        ${dots}${labels}
      </svg>`;
  }

  function renderBarHistogram(container, rows, valueKey, accent = "#38e8ff", unit = "") {
    if (!container) return;
    if (!Array.isArray(rows) || !rows.length) {
      container.innerHTML = `<div class="empty-state">No data available</div>`;
      return;
    }
    const w = 620, h = 148, padL = 34, padR = 12, padT = 14, padB = 24;
    const innerW = w - padL - padR, innerH = h - padT - padB;
    const maxVal = Math.max(1, ...rows.map((r) => Number(r[valueKey] || 0)));
    const slot = innerW / rows.length;
    const barW = Math.max(6, slot * 0.54);
    const bars = rows.map((r, i) => {
      const val = Number(r[valueKey] || 0);
      const bh = Math.max(2, (val / maxVal) * innerH);
      const x = padL + i * slot + (slot - barW) / 2;
      const y = padT + innerH - bh;
      const lbl = (r.day || "").slice(5);
      return `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${barW.toFixed(1)}" height="${bh.toFixed(1)}" fill="${accent}" opacity="0.72" rx="1"><title>${esc(r.day)}: ${val}${esc(unit)}</title></rect><rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${barW.toFixed(1)}" height="2" fill="#dffaff"/>${i % 2 === 0 ? `<text x="${(x + barW / 2).toFixed(1)}" y="${h - 7}" text-anchor="middle" fill="#7ab0c2" font-family="ui-monospace,monospace" font-size="9">${esc(lbl)}</text>` : ""}`;
    }).join("");
    const trendPts = rows.map((r, i) => {
      const val = Number(r[valueKey] || 0);
      const x = padL + i * slot + slot / 2;
      const y = padT + innerH - (val / maxVal) * innerH;
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    }).join(" ");
    container.innerHTML = `
      <svg viewBox="0 0 ${w} ${h}" width="100%" height="100%" preserveAspectRatio="xMidYMid meet">
        <line x1="${padL}" y1="${padT}" x2="${w - padR}" y2="${padT}" stroke="rgba(56,232,255,0.12)" stroke-dasharray="3 4"/>
        <text x="${padL - 5}" y="${padT + 4}" text-anchor="end" fill="#7ab0c2" font-family="ui-monospace,monospace" font-size="9">${Math.round(maxVal)}${esc(unit)}</text>
        <line x1="${padL}" y1="${padT + innerH}" x2="${w - padR}" y2="${padT + innerH}" stroke="rgba(56,232,255,0.28)"/>
        ${bars}
        <polyline points="${trendPts}" fill="none" stroke="#9bf3ff" stroke-width="1.4" opacity="0.85"/>
      </svg>`;
  }

  function renderHorizontalBars(container, projects) {
    if (!container) return;
    const rows = Array.isArray(projects) ? projects.slice(0, 7) : [];
    if (!rows.length) {
      container.innerHTML = `<div class="empty-state">No scoped projects yet</div>`;
      return;
    }
    const maxTotal = Math.max(1, ...rows.map((p) => Number(p.active_count || 0)));
    container.innerHTML = rows.map((p) => {
      const act = Number(p.active_count || 0);
      const st = Number(p.stale_count || 0);
      const fresh = Math.max(0, act - st);
      const freshPct = (fresh / maxTotal) * 100;
      const stalePct = (st / maxTotal) * 100;
      return `
        <div style="margin-bottom:0.48rem">
          <div style="display:flex;justify-content:space-between;font-family:var(--font-mono);font-size:0.68rem;margin-bottom:2px">
            <span style="color:#d8f3fa;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;max-width:72%">${esc(p.project)}</span>
            <span style="color:#7ab0c2">${fresh}/${act}${st ? ` · <span style="color:#ffbe55">${st}s</span>` : ""}</span>
          </div>
          <div style="height:6px;background:rgba(56,232,255,0.1);display:flex;border-radius:1px;overflow:hidden">
            <span style="width:${freshPct.toFixed(1)}%;background:#38e8ff;box-shadow:0 0 6px #38e8ff"></span>
            <span style="width:${stalePct.toFixed(1)}%;background:#ffbe55"></span>
          </div>
        </div>`;
    }).join("");
  }

  function renderSegmentedPie(container, categories) {
    if (!container) return;
    const rows = Array.isArray(categories) ? categories.filter((c) => Number(c.count || 0) > 0).slice(0, 6) : [];
    if (!rows.length) {
      container.innerHTML = `<div class="empty-state">No document categories</div>`;
      return;
    }
    const colors = ["#38e8ff", "#1aa7c2", "#7be9ff", "#0f6e8c", "#ffbe55", "#4dffb8"];
    const total = rows.reduce((a, b) => a + Number(b.count || 0), 0) || 1;
    let angle = 0;
    const slices = rows.map((r, i) => {
      const sweep = (Number(r.count) / total) * 360;
      const start = angle;
      const end = angle + Math.max(2, sweep - 1.5);
      angle += sweep;
      const rad = (d) => ((d - 90) * Math.PI) / 180;
      const cx = 62, cy = 62, R = 50;
      const x1 = cx + R * Math.cos(rad(start)), y1 = cy + R * Math.sin(rad(start));
      const x2 = cx + R * Math.cos(rad(end)), y2 = cy + R * Math.sin(rad(end));
      const large = end - start > 180 ? 1 : 0;
      return `<path d="M ${cx} ${cy} L ${x1.toFixed(1)} ${y1.toFixed(1)} A ${R} ${R} 0 ${large} 1 ${x2.toFixed(1)} ${y2.toFixed(1)} Z" fill="${colors[i % colors.length]}" opacity="0.88"><title>${esc(r.category)}: ${r.count}</title></path>`;
    }).join("");
    const legend = rows.map((r, i) => `<div style="display:flex;align-items:center;justify-content:space-between;gap:6px;font-family:var(--font-mono);font-size:0.68rem"><span style="display:flex;align-items:center;gap:5px;color:#d8f3fa"><span style="width:8px;height:8px;background:${colors[i % colors.length]};display:inline-block"></span>${esc(r.category)}</span><span style="color:#7ab0c2">${r.count}</span></div>`).join("");
    container.innerHTML = `<div style="display:flex;align-items:center;gap:0.8rem;flex-wrap:wrap"><svg viewBox="0 0 124 124" width="124" height="124" role="img" aria-label="Document categories">${slices}<circle cx="62" cy="62" r="22" fill="#040b14" stroke="rgba(56,232,255,0.35)" stroke-width="1"/><text x="62" y="66" text-anchor="middle" fill="#dffaff" font-family="ui-monospace,monospace" font-size="11" font-weight="700">${total}</text></svg><div style="flex:1;min-width:120px;display:flex;flex-direction:column;gap:0.28rem">${legend}</div></div>`;
  }

  return {
    renderAiCoreHud,
    renderRadialGauge,
    renderLayeredAreaChart,
    renderBarHistogram,
    renderHorizontalBars,
    renderSegmentedPie,
  };
})();
