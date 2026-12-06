// NomaYeah documentation site behaviour: copy buttons, TOC highlight, mobile nav fallback, docs search.

const isJa = document.documentElement.lang.toLowerCase().startsWith('ja');

// --- Copy buttons (Invoker Commands with a click fallback) ---
const timers = new WeakMap();
let lastMessage = '';

function legacyCopy(text) {
  const previousFocus = document.activeElement;
  const field = Object.assign(document.createElement('textarea'), { value: text });
  field.setAttribute('readonly', '');
  field.style.cssText = 'position:fixed;inset-block-start:0;opacity:0';
  document.body.append(field);
  field.select();
  try {
    return document.execCommand('copy');
  } finally {
    field.remove();
    previousFocus?.focus({ preventScroll: true });
  }
}

function report(button, ok) {
  const tip = button.nextElementSibling;
  if (!tip) return;
  clearTimeout(timers.get(button));
  button.removeAttribute('data-copied');
  button.removeAttribute('data-failed');
  let message = ok
    ? (isJa ? 'コピーしました' : 'Copied')
    : (isJa ? 'コピーできませんでした' : 'Copy failed');
  if (message === lastMessage) message += '\u00A0';
  lastMessage = message;
  tip.textContent = '';
  void button.offsetWidth;
  button.setAttribute(ok ? 'data-copied' : 'data-failed', '');
  requestAnimationFrame(() => (tip.textContent = message));
  timers.set(button, setTimeout(() => {
    button.removeAttribute('data-copied');
    button.removeAttribute('data-failed');
    tip.textContent = '';
  }, 2000));
}

async function copy(button, target) {
  const text = target.innerText.trim();
  if (!text) return;
  try {
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      if (!legacyCopy(text)) throw new Error('copy failed');
    }
    report(button, true);
  } catch {
    report(button, false);
  }
}

if ('CommandEvent' in window) {
  document.addEventListener('command', (event) => {
    if (event.command === '--copy') copy(event.source, event.target);
  }, true);
} else {
  document.addEventListener('click', (event) => {
    if (event.defaultPrevented) return;
    const button = event.target.closest('button[command="--copy"]');
    if (!button) return;
    const target = document.getElementById(button.getAttribute('commandfor'));
    if (target) copy(button, target);
  });
}

// --- Mobile popover navigation: close on anchor click & fallback when Popover API is absent ---
const siteMenu = document.getElementById('site-menu');
if (siteMenu) {
  siteMenu.addEventListener('click', (event) => {
    const link = event.target.closest('a');
    if (!link) return;
    if (typeof siteMenu.hidePopover === 'function') {
      try {
        if (siteMenu.matches(':popover-open')) siteMenu.hidePopover();
      } catch {
        // Ignore when not in top layer
      }
    } else {
      siteMenu.classList.remove(':popover-open');
    }
  });

  if (!Object.hasOwn(HTMLElement.prototype, 'popover')) {
    const menuBtn = document.querySelector('.menu-button');
    menuBtn?.addEventListener('click', () => {
      siteMenu.classList.toggle(':popover-open');
    });
  }
}

// --- Docs table of contents: mark the section in view ---
const tocLinks = [...document.querySelectorAll('.toc a[href^="#"]')];
if (tocLinks.length > 0) {
  const byId = new Map(tocLinks.map((a) => [a.getAttribute('href').slice(1), a]));
  const setCurrent = (id) => {
    for (const [key, link] of byId) {
      if (key === id) link.setAttribute('aria-current', 'true');
      else link.removeAttribute('aria-current');
    }
  };
  const observer = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      if (entry.isIntersecting) setCurrent(entry.target.id);
    }
  }, { rootMargin: '-20% 0px -70% 0px', threshold: 0 });
  for (const id of byId.keys()) {
    const heading = document.getElementById(id);
    if (heading) observer.observe(heading);
  }
  setCurrent(tocLinks[0].getAttribute('href').slice(1));
}

// --- Docs sidebar: collapsed by default on narrow screens, always open on wide ones ---
for (const details of document.querySelectorAll('details[data-collapse-narrow]')) {
  if (matchMedia('(max-width: 860px)').matches) details.open = false;
}

// --- Docs search (section index over HTTP(S), graceful sidebar-nav filter fallback on file://) ---
const searchInput = document.querySelector('.doc-search input[type="search"]');
if (searchInput) {
  const wrap = searchInput.closest('.doc-search-wrap');
  const statusEl = wrap?.querySelector('.doc-search-status');
  const resultsEl = wrap?.querySelector('.doc-search-results');
  const navEl = document.querySelector('.doc-nav');
  const indexUrl = searchInput.dataset.searchIndex;
  const langKey = isJa ? 'ja' : 'en';
  let cachedIndex = null;

  function fallbackItems() {
    if (!navEl) return [];
    return [...navEl.querySelectorAll('a')].map((a) => ({
      title: a.textContent.trim(),
      section: '',
      href: a.getAttribute('href') || '',
      keywords: a.textContent.trim(),
    }));
  }

  async function loadIndex() {
    if (cachedIndex) return cachedIndex;
    if (!indexUrl) {
      cachedIndex = fallbackItems();
      return cachedIndex;
    }
    try {
      const res = await fetch(indexUrl);
      if (!res.ok) throw new Error('status');
      const data = await res.json();
      cachedIndex = Array.isArray(data[langKey]) ? data[langKey] : fallbackItems();
    } catch {
      cachedIndex = fallbackItems();
    }
    return cachedIndex;
  }

  function renderResults(items, query) {
    if (!resultsEl || !statusEl) return;
    resultsEl.textContent = '';
    if (!query) {
      resultsEl.hidden = true;
      statusEl.hidden = true;
      statusEl.textContent = '';
      if (navEl) navEl.hidden = false;
      return;
    }
    if (navEl) navEl.hidden = true;
    const shown = items.slice(0, 12);
    statusEl.hidden = false;
    statusEl.textContent = shown.length > 0
      ? (isJa ? `${items.length} 件一致` : `${items.length} matches`)
      : (isJa ? '一致する項目がありません' : 'No matches');
    resultsEl.hidden = shown.length === 0;
    for (const item of shown) {
      const li = document.createElement('li');
      const a = document.createElement('a');
      a.href = item.href;
      a.textContent = item.section || item.title;
      if (item.section) {
        const meta = document.createElement('small');
        meta.textContent = item.title;
        a.append(meta);
      }
      li.append(a);
      resultsEl.append(li);
    }
  }

  searchInput.addEventListener('input', async () => {
    const raw = searchInput.value.trim();
    if (!raw) {
      renderResults([], '');
      return;
    }
    const terms = raw.toLowerCase().split(/\s+/).filter(Boolean);
    const items = await loadIndex();
    const matches = items.filter((item) => {
      const hay = `${item.title} ${item.section} ${item.keywords}`.toLowerCase();
      return terms.every((t) => hay.includes(t));
    });
    renderResults(matches, raw);
  });

  searchInput.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && searchInput.value) {
      searchInput.value = '';
      renderResults([], '');
    }
  });
}
