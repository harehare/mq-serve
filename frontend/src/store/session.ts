import type { Session } from "../types";

const KEY = "mq-serve-session";

const defaultSession: Session = {
  currentPath: null,
  openPaths: [],
  query: ".",
  viewMode: "list",
  theme: "system",
  wideView: false,
  showToc: false,
  tocWidth: 220,
  showRaw: false,
  fontSize: "medium",
  groupOrder: [],
  fileOrder: {},
  sidebarLabel: {},
  sidebarOpen: true,
  queryAll: false,
  queryHistory: [],
  savedQueries: [],
};

export function loadSession(): Session {
  try {
    const raw = localStorage.getItem(KEY);
    if (!raw) return { ...defaultSession };
    return { ...defaultSession, ...JSON.parse(raw), openPaths: [] };
  } catch {
    return { ...defaultSession };
  }
}

export function saveSession(session: Session): void {
  try {
    localStorage.setItem(KEY, JSON.stringify({ ...session, openPaths: [] }));
  } catch {
    // localStorage unavailable
  }
}
