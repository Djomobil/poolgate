// DOM building and in-place patching. Text always goes through text nodes, never innerHTML.

const SVG_NS = 'http://www.w3.org/2000/svg';

function build(el, attrs, children) {
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (v == null || v === false) continue;
      if (k === 'class' && Array.isArray(v)) {
        const c = v.filter(Boolean).join(' ');
        if (c) el.setAttribute('class', c);
      } else if (k === 'style' && typeof v === 'object') {
        el.setAttribute('style', Object.entries(v).map(([p, x]) => `${p}:${x}`).join(';'));
      } else if (k === 'value' && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT')) {
        el.setAttribute('data-value', String(v));
        el.value = String(v);
        if (el.tagName !== 'SELECT') el.setAttribute('value', String(v));
      } else if (k === 'checked' || k === 'selected') {
        el[k] = true;
        el.setAttribute(k, '');
      } else {
        el.setAttribute(k, v === true ? '' : String(v));
      }
    }
  }
  append(el, children);
  return el;
}

function append(el, children) {
  for (const c of children) {
    if (c == null || c === false || c === true) continue;
    if (Array.isArray(c)) append(el, c);
    else if (c instanceof Node) el.appendChild(c);
    else el.appendChild(document.createTextNode(String(c)));
  }
}

// `h('button', {class: 'btn', 'data-action': 'x'}, t('common.save'))`.
export function h(tag, attrs, ...children) {
  if (attrs && (attrs instanceof Node || typeof attrs !== 'object' || Array.isArray(attrs))) {
    children.unshift(attrs);
    attrs = null;
  }
  return build(document.createElement(tag), attrs, children);
}

export function s(tag, attrs, ...children) {
  return build(document.createElementNS(SVG_NS, tag), attrs, children);
}

const keyOf = (n) => (n.nodeType === 1 ? n.getAttribute('data-key') : null);

function sameKind(a, b) {
  return a.nodeType === b.nodeType && a.nodeName === b.nodeName && keyOf(a) === keyOf(b);
}

function syncAttrs(from, to) {
  for (const a of [...from.attributes]) {
    if (!to.hasAttribute(a.name)) from.removeAttribute(a.name);
  }
  for (const a of to.attributes) {
    if (from.getAttribute(a.name) !== a.value) from.setAttribute(a.name, a.value);
  }
}

function syncFormState(from, to) {
  const tag = from.tagName;
  if (tag !== 'INPUT' && tag !== 'SELECT' && tag !== 'TEXTAREA') return;
  if (from === document.activeElement) return;
  if (from.type === 'checkbox' || from.type === 'radio') {
    if (from.checked !== to.checked) from.checked = to.checked;
  } else if (tag === 'SELECT') {
    const v = to.getAttribute('data-value');
    if (v != null && from.value !== v) from.value = v;
  } else if (from.value !== to.value) {
    from.value = to.value;
  }
}

// Makes `from` look like `to` while keeping the nodes that did not change, so focus, scroll
// position, open selects and typed text survive a refresh. Children with `data-key` are matched
// by key; others by position and tag. An element with `data-keep` keeps its children as they are.
export function morph(from, to) {
  if (!sameKind(from, to)) {
    from.replaceWith(to);
    return to;
  }
  if (from.nodeType === 3 || from.nodeType === 8) {
    if (from.nodeValue !== to.nodeValue) from.nodeValue = to.nodeValue;
    return from;
  }
  syncAttrs(from, to);
  syncFormState(from, to);
  if (to.chartData) from.chartData = to.chartData;
  if (from.hasAttribute('data-keep')) return from;
  morphChildren(from, to);
  return from;
}

export function morphChildren(from, to) {
  const keyed = new Map();
  for (const c of from.childNodes) {
    const k = keyOf(c);
    if (k) keyed.set(k, c);
  }
  let ref = from.firstChild;
  for (const nc of [...to.childNodes]) {
    const k = keyOf(nc);
    let match = null;
    if (k) match = keyed.get(k) ?? null;
    else if (ref && !keyOf(ref) && sameKind(ref, nc)) match = ref;
    if (match) {
      if (k) keyed.delete(k);
      if (match === ref) ref = ref.nextSibling;
      else from.insertBefore(match, ref);
      morph(match, nc);
    } else {
      from.insertBefore(nc, ref);
    }
  }
  while (ref) {
    const next = ref.nextSibling;
    from.removeChild(ref);
    ref = next;
  }
}

// Copies text to the clipboard. Falls back to selecting `fallbackEl` (an input or textarea)
// when the page is not a secure context. Resolves true when the text was copied.
export async function copyText(text, fallbackEl) {
  if (navigator.clipboard && window.isSecureContext) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Permission refused: fall through to the selection path.
    }
  }
  if (fallbackEl) {
    fallbackEl.focus();
    fallbackEl.select();
    try {
      if (document.execCommand('copy')) return true;
    } catch {
      // Selection stays so the user can copy by hand.
    }
  }
  return false;
}
