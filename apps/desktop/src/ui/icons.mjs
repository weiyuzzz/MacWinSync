const paths = {
  brand: 'M3 8h13m-4-4 4 4-4 4M21 16H8m4-4-4 4 4 4M4 12v5h.01M20 7v5',
  overview: 'M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z',
  devices: 'M2 4h14v11H2zM7 19h4m-2-4v4M18 8h4v12h-6v-3',
  files: 'M3 7V5a1 1 0 0 1 1-1h5l3 3h8a1 1 0 0 1 1 1v11H3z',
  clipboard: 'M8 4H5v17h14V4h-3M8 3h8v4H8zm0 9h8m-8 4h5',
  settings: 'M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8zM10 2h4l.5 2.5 2 .9 2.2-1.4 2.8 2.8-1.4 2.2.9 2 2 .5v3l-2.5.5-.9 2 1.4 2.2-2.8 2.8-2.2-1.4-2 .9-.5 2h-3l-.5-2.5-2-.9-2.2 1.4-2.8-2.8 1.4-2.2-.9-2-2-.5v-3l2.5-.5.9-2-1.4-2.2 2.8-2.8 2.2 1.4 2-.9z',
  plus: 'M12 5v14M5 12h14',
  sync: 'M3 8h17m-4-4 4 4-4 4m5 4H4m4-4-4 4 4 4',
  screen: 'M3 4h18v13H3zm6 17h6m-3-4v4',
  laptop: 'M4 4h16v12H4zm0 12-2 4h20l-2-4',
  pause: 'M9 5v14m6-14v14',
  play: 'm8 5 12 7-12 7z',
  arrow: 'm9 18 6-6-6-6',
  back: 'm14 6-6 6 6 6',
  refresh: 'M20 11a8 8 0 1 0-2 6m2-13v7h-7',
  shield: 'M12 22s7-3 7-10V5l-7-3-7 3v7c0 7 7 10 7 10zm-3-10 2 2 4-4',
  logs: 'M5 3h10l4 4v14H5zm3 7h8m-8 4h8m-8 4h5',
  search: 'M10.5 4a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13zM16 16l4 4',
  copy: 'M8 8h12v12H8zM4 15V4h11',
  image: 'M3 4h18v16H3zm4 11 3-3 4 4 2-2 3 3M8 9h.01',
  text: 'M4 6h16m-8 0v13m-3 0h6',
  close: 'm6 6 12 12M18 6 6 18',
  info: 'M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20zm0-11v6m0-10h.01',
  warning: 'm12 3 10 17H2zM12 9v4m0 3h.01',
  key: 'M9 3a6 6 0 1 0 4 10.5L21 21v-5h-3v-3l-3-3A6 6 0 0 0 9 3zM7 8h.01',
  activity: 'M3 12h4l3-7 4 14 3-7h4',
  external: 'M13 4h7v7m0-7-9 9m8 0v7H4V5h7',
};

export function icon(name, size = 16) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('width', size);
  svg.setAttribute('height', size);
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('class', 'icon');
  const path = document.createElementNS(svg.namespaceURI, 'path');
  path.setAttribute('d', paths[name]);
  svg.append(path);
  return svg;
}
