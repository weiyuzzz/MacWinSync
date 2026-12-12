import { icon } from './icons.mjs';

export function h(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value == null || value === false) continue;
    if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, value === true ? '' : String(value));
  }
  for (const child of children.flat(Infinity)) {
    if (child != null && child !== false) node.append(child);
  }
  return node;
}

export function button(label, action, { symbol, kind = '', disabled, compact, key } = {}) {
  return h('button', {
    type: 'button', class: ['button', kind, compact && 'icon-button'].filter(Boolean).join(' '),
    disabled, 'aria-disabled': disabled || null, title: compact ? label : null,
    'aria-label': compact ? label : null, 'data-focus': key ?? label, onclick: action,
  }, symbol && icon(symbol), compact ? null : label);
}

export function copyButton(label, value, copy) {
  return button(label, () => copy(value), { symbol: 'copy', compact: true, kind: 'plain' });
}

export function row(title, detail, controls, symbol) {
  return h('div', { class: 'row' }, symbol && h('div', { class: 'row-icon' }, typeof symbol === 'string' ? icon(symbol, 18) : symbol),
    h('div', { class: 'row-body' }, h('div', { class: 'row-title' }, title),
      detail && h('div', { class: 'row-detail' }, detail)), controls);
}

export function group(title, ...children) {
  return h('section', { class: 'group' }, h('h2', {}, title), ...children);
}

export function empty(symbol, title, detail, action) {
  return h('div', { class: 'empty' }, h('span', { class: 'empty-icon' }, icon(symbol, 22)),
    h('strong', {}, title), h('p', {}, detail), action);
}

export function status(label, key) {
  return h('span', { class: 'status', 'data-state': key }, h('span', { class: 'dot', 'aria-hidden': 'true' }), label);
}

export function field(label, input, detail) {
  return h('label', { class: 'field' }, h('span', {}, label), input, detail && h('small', {}, detail));
}

export function notice(text, tone = 'warn') {
  return h('div', { class: 'notice ' + tone }, icon(tone === 'info' ? 'info' : 'warning'), h('span', {}, text));
}
