(function (root, factory) {
  const presentation = factory();
  if (typeof module === 'object' && module.exports) module.exports = presentation;
  else root.BroGlowPresentation = presentation;
})(typeof window === 'undefined' ? globalThis : window, function () {
  'use strict';
  const escape = value => String(value).replace(/[&<>"']/g, character => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  })[character]);

  function tokens(n) {
    if (n >= 1e6) return (n / 1e6).toFixed(1) + 'M';
    if (n >= 1e3) return Math.round(n / 1e3) + 'k';
    return String(n);
  }

  // Date.parse stops at milliseconds. Rust also compares the remaining
  // fractional digits of RFC 3339 timestamps when ordering sessions.
  function submillis(iso) {
    const fraction = /\.(\d+)/.exec(iso)?.[1] || '';
    return Number(fraction.slice(3, 9).padEnd(6, '0'));
  }

  function byRecency(a, b) {
    const first = Date.parse(a.lastUpdated);
    const second = Date.parse(b.lastUpdated);
    if (!Number.isFinite(first) || !Number.isFinite(second)) {
      return Number(Number.isFinite(second)) - Number(Number.isFinite(first));
    }
    return second - first || submillis(b.lastUpdated) - submillis(a.lastUpdated);
  }

  function agentMark(agent, showName) {
    const a11y = showName ? ' aria-hidden="true"' : ` role="img" aria-label="${escape(agent.label)}"`;
    return agent.icon
      ? `<svg class="agicon" viewBox="0 0 16 16"${a11y}><path d="${escape(agent.icon)}"/></svg>`
      : `<span class="badge"${a11y}>${escape(agent.badge || '')}</span>`;
  }

  function menuBarUsage(usage) {
    const agents = (usage?.agents || []).filter(agent => Number.isFinite(agent.limits?.[0]?.usedPercent));
    if (agents.length) return {
      html: agents.map(agent => `<span class="usage-agent">${agentMark(agent, false)} ${Math.round(agent.limits[0].usedPercent)}%</span>`).join('<span aria-hidden="true"> · </span>'),
      label: agents.map(agent => `${agent.label} ${Math.round(agent.limits[0].usedPercent)}%`).join(' · '),
    };
    const total = Number.isFinite(usage?.todayTokens) && usage.todayTokens > 0 ? `${tokens(usage.todayTokens)} tok` : '';
    return { html: total, label: total };
  }

  return { tokens, agentMark, menuBarUsage, byRecency };
});
