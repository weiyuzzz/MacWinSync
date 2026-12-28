function saved(key, allowed) {
  try {
    const value = localStorage.getItem('macwinsync.ui.' + key);
    return allowed.includes(value) ? value : 'system';
  } catch { return 'system'; }
}

export const preferences = {
  theme: saved('theme', ['light', 'dark']),
  language: saved('language', ['en', 'zh']),
  checkOnStart: saved('checkOnStart', ['on', 'off']) === 'on' ? 'on' : 'off',
};

export function applyPreferences(systemTheme) {
  const language = preferences.language === 'system'
    ? (/^zh(?:-|$)/i.test(navigator.language) ? 'zh' : 'en') : preferences.language;
  document.documentElement.lang = language === 'zh' ? 'zh-CN' : 'en';
  document.documentElement.dataset.theme = preferences.theme === 'system'
    ? (systemTheme.matches ? 'dark' : 'light') : preferences.theme;
  return language;
}

export function savePreference(key, value) {
  localStorage.setItem('macwinsync.ui.' + key, value);
  preferences[key] = value;
}
