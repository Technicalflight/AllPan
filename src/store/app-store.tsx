// 前端状态。网盘、文件和传输任务都来自 Rust 端（lib/api）：目录内容按 driveId + fid 缓存，
// 传输任务由后端调度，状态和进度通过事件推送过来。
import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  type Dispatch,
  type ReactNode,
} from "react";
import { toast } from "sonner";
import { api, ApiError, errorMessage, onTransferUpdate } from "@/lib/api";
import type { AppSettings, DriveAccount, DriveFile, DriveKind, TransferTask } from "@/types/drive";

type DriveTree = Record<string, DriveFile[]>;
type Tree = Record<string, DriveTree>;

interface State {
  /** 网盘列表读取完成前不显示欢迎页，避免启动时闪一下 */
  drivesLoaded: boolean;
  drives: DriveAccount[];
  tree: Tree;
  transfers: TransferTask[];
  settings: AppSettings;
}

type Action =
  | { type: "setDrives"; drives: DriveAccount[] }
  | { type: "addDrive"; drive: DriveAccount }
  | { type: "updateDrive"; drive: DriveAccount }
  | { type: "removeDrive"; id: string }
  | { type: "setChildren"; driveId: string; fid: string; files: DriveFile[] }
  | { type: "createFolder"; driveId: string; parentFid: string; folder: DriveFile }
  | { type: "rename"; driveId: string; parentFid: string; fid: string; name: string }
  | { type: "deleteFiles"; driveId: string; parentFid: string; fids: string[] }
  | { type: "invalidateDrive"; driveId: string }
  | { type: "addTransfers"; tasks: TransferTask[] }
  | { type: "updateTransfer"; task: TransferTask }
  | { type: "removeTransfer"; id: string }
  | { type: "clearDone" }
  | { type: "updateSettings"; patch: Partial<AppSettings> };

const SETTINGS_KEY = "allpan.settings";
const DEFAULT_SETTINGS: AppSettings = {
  downloadDir: "",
  maxConcurrent: 3,
  connections: 8,
  speedLimit: 0,
  speedWindow: { enabled: false, start: "23:00", end: "08:00", kbPerSec: 512 },
  notify: true,
  confirmDelete: true,
  closeAction: "ask",
  viewMode: "list",
};
/** 上传完成后延迟刷新目标目录，同一目录连续完成多个文件时只刷新一次 */
const REFRESH_DELAY_MS = 800;

function normalizeSpeedWindow(raw: unknown): AppSettings["speedWindow"] {
  const value = (raw ?? {}) as Partial<AppSettings["speedWindow"]>;
  const hhmm = (v: unknown, fallback: string) =>
    typeof v === "string" && /^\d{1,2}:\d{2}$/.test(v.trim()) ? v.trim() : fallback;
  const kb = Math.max(0, Math.floor(Number(value.kbPerSec) || 0));
  return {
    enabled: value.enabled === true,
    start: hhmm(value.start, "23:00"),
    end: hhmm(value.end, "08:00"),
    kbPerSec: kb,
  };
}

function loadSettings(): AppSettings {
  try {
    const raw = localStorage.getItem(SETTINGS_KEY);
    if (!raw) return DEFAULT_SETTINGS;
    const parsed = JSON.parse(raw) as Partial<AppSettings>;
    return {
      downloadDir: typeof parsed.downloadDir === "string" ? parsed.downloadDir : DEFAULT_SETTINGS.downloadDir,
      maxConcurrent: Math.min(5, Math.max(1, Number(parsed.maxConcurrent) || DEFAULT_SETTINGS.maxConcurrent)),
      connections: Math.min(32, Math.max(1, Number(parsed.connections) || DEFAULT_SETTINGS.connections)),
      speedLimit: Math.max(0, Math.floor(Number(parsed.speedLimit) || 0)),
      speedWindow: normalizeSpeedWindow(parsed.speedWindow),
      notify: typeof parsed.notify === "boolean" ? parsed.notify : DEFAULT_SETTINGS.notify,
      confirmDelete:
        typeof parsed.confirmDelete === "boolean" ? parsed.confirmDelete : DEFAULT_SETTINGS.confirmDelete,
      closeAction: parsed.closeAction === "tray" || parsed.closeAction === "exit" ? parsed.closeAction : "ask",
      viewMode: parsed.viewMode === "grid" ? "grid" : "list",
    };
  } catch {
    return DEFAULT_SETTINGS;
  }
}

function init(): State {
  return {
    drivesLoaded: false,
    drives: [],
    tree: {},
    transfers: [],
    settings: loadSettings(),
  };
}

function setChildren(tree: Tree, driveId: string, fid: string, children: DriveFile[]): Tree {
  return { ...tree, [driveId]: { ...tree[driveId], [fid]: children } };
}

function removeSubtree(driveTree: DriveTree, fid: string) {
  for (const child of driveTree[fid] ?? []) {
    if (child.isDir) removeSubtree(driveTree, child.fid);
  }
  delete driveTree[fid];
}

function reducer(state: State, action: Action): State {
  switch (action.type) {
    case "setDrives":
      return { ...state, drivesLoaded: true, drives: action.drives };
    case "addDrive":
      return {
        ...state,
        drives: [...state.drives, action.drive],
        tree: { ...state.tree, [action.drive.id]: {} },
      };
    case "updateDrive":
      return { ...state, drives: state.drives.map((d) => (d.id === action.drive.id ? action.drive : d)) };
    case "removeDrive": {
      const tree = { ...state.tree };
      delete tree[action.id];
      return { ...state, drives: state.drives.filter((d) => d.id !== action.id), tree };
    }
    case "setChildren":
      return { ...state, tree: setChildren(state.tree, action.driveId, action.fid, action.files) };
    case "createFolder": {
      const siblings = state.tree[action.driveId]?.[action.parentFid] ?? [];
      const tree = setChildren(state.tree, action.driveId, action.parentFid, [...siblings, action.folder]);
      return { ...state, tree: setChildren(tree, action.driveId, action.folder.fid, []) };
    }
    case "rename": {
      const driveTree = { ...state.tree[action.driveId] };
      const siblings = driveTree[action.parentFid] ?? [];
      // WebDAV、百度等用路径当 fid，改名后旧 fid 下缓存的子目录都失效了，进去时重新读取
      if (siblings.some((f) => f.fid === action.fid && f.isDir)) removeSubtree(driveTree, action.fid);
      driveTree[action.parentFid] = siblings.map((f) => (f.fid === action.fid ? { ...f, name: action.name } : f));
      return { ...state, tree: { ...state.tree, [action.driveId]: driveTree } };
    }
    case "deleteFiles": {
      const driveTree = { ...state.tree[action.driveId] };
      const fids = new Set(action.fids);
      const siblings = driveTree[action.parentFid] ?? [];
      for (const f of siblings) {
        if (fids.has(f.fid) && f.isDir) removeSubtree(driveTree, f.fid);
      }
      driveTree[action.parentFid] = siblings.filter((f) => !fids.has(f.fid));
      return { ...state, tree: { ...state.tree, [action.driveId]: driveTree } };
    }
    case "invalidateDrive":
      return { ...state, tree: { ...state.tree, [action.driveId]: {} } };
    case "addTransfers": {
      // 命令返回的是添加时的快照，事件可能已经先到，已有的任务以事件为准
      const known = new Set(state.transfers.map((t) => t.id));
      const fresh = action.tasks.filter((t) => !known.has(t.id));
      return fresh.length ? { ...state, transfers: [...state.transfers, ...fresh] } : state;
    }
    case "updateTransfer": {
      const { task } = action;
      const exists = state.transfers.some((t) => t.id === task.id);
      return {
        ...state,
        transfers: exists ? state.transfers.map((t) => (t.id === task.id ? task : t)) : [...state.transfers, task],
      };
    }
    case "removeTransfer":
      return { ...state, transfers: state.transfers.filter((t) => t.id !== action.id) };
    case "clearDone":
      return { ...state, transfers: state.transfers.filter((t) => t.status !== "done") };
    case "updateSettings":
      return { ...state, settings: { ...state.settings, ...action.patch } };
  }
}

// 只依赖 dispatch 和读取最新状态的函数，创建一次后引用保持不变，组件可以放心写进 effect 依赖
function createActions(dispatch: Dispatch<Action>, getState: () => State) {
  // 已移除的任务可能还有在途的进度事件，收到时忽略
  const removedTransfers = new Set<string>();
  const refreshTimers = new Map<string, number>();
  const report = (title: string) => (e: unknown) => {
    toast.error(title, { description: errorMessage(e) });
  };

  async function loadChildren(driveId: string, fid: string) {
    const files = await api.listFiles(driveId, fid);
    dispatch({ type: "setChildren", driveId, fid, files });
  }

  // 只刷新打开过的目录；没打开过的，进去时自然会加载
  function refreshLater(driveId: string, fid: string) {
    if (getState().tree[driveId]?.[fid] === undefined) return;
    const key = `${driveId}\n${fid}`;
    window.clearTimeout(refreshTimers.get(key));
    refreshTimers.set(
      key,
      window.setTimeout(() => {
        refreshTimers.delete(key);
        loadChildren(driveId, fid).catch(() => {});
      }, REFRESH_DELAY_MS),
    );
  }

  return {
    loadChildren,
    async addDrive(input: { kind: DriveKind; name: string; credentials: Record<string, string> }) {
      const drive = await api.addDrive(input.kind, input.name, input.credentials);
      dispatch({ type: "addDrive", drive });
      return drive;
    },
    /** 后端已经添加好的账号（如扫码登录），只同步到前端 */
    insertDrive: (drive: DriveAccount) => dispatch({ type: "addDrive", drive }),
    async removeDrive(id: string) {
      await api.removeDrive(id);
      dispatch({ type: "removeDrive", id });
    },
    async refreshQuota(id: string) {
      const drive = await api.refreshQuota(id);
      dispatch({ type: "updateDrive", drive });
    },
    async createFolder(driveId: string, parentFid: string, name: string) {
      const folder = await api.createFolder(driveId, parentFid, name);
      dispatch({ type: "createFolder", driveId, parentFid, folder });
    },
    async rename(driveId: string, parentFid: string, fid: string, name: string) {
      await api.renameFile(driveId, fid, name);
      dispatch({ type: "rename", driveId, parentFid, fid, name });
      // 用路径当 fid 的网盘改名后 fid 也变了，重新读一遍父目录拿到新的 fid，
      // 否则接着打开、下载、删除这一项都会报路径不存在
      loadChildren(driveId, parentFid).catch(() => {});
    },
    /** 逐个改名，一项失败不影响其他项；结束后重新读一遍目录。返回失败的项 */
    async renameMany(driveId: string, parentFid: string, items: { fid: string; name: string }[]) {
      const failed: { name: string; error: unknown }[] = [];
      for (const item of items) {
        try {
          await api.renameFile(driveId, item.fid, item.name);
          dispatch({ type: "rename", driveId, parentFid, fid: item.fid, name: item.name });
        } catch (error) {
          failed.push({ name: item.name, error });
        }
      }
      loadChildren(driveId, parentFid).catch(() => {});
      return failed;
    },
    async deleteFiles(driveId: string, parentFid: string, fids: string[]) {
      try {
        await api.deleteFiles(driveId, fids);
      } catch (e) {
        // 逐个删除时中途失败，前面的可能已经删掉了，重新拉取目录保持一致
        loadChildren(driveId, parentFid).catch(() => {});
        throw e;
      }
      dispatch({ type: "deleteFiles", driveId, parentFid, fids });
    },
    async moveFiles(driveId: string, fromFid: string, fids: string[], targetFid: string) {
      try {
        await api.moveFiles(driveId, fids, targetFid);
      } catch (e) {
        // 部分成功时两边都可能变了
        loadChildren(driveId, fromFid).catch(() => {});
        refreshLater(driveId, targetFid);
        throw e;
      }
      dispatch({ type: "deleteFiles", driveId, parentFid: fromFid, fids });
      refreshLater(driveId, targetFid);
    },
    async copyFiles(driveId: string, fids: string[], targetFid: string) {
      try {
        await api.copyFiles(driveId, fids, targetFid);
      } finally {
        refreshLater(driveId, targetFid);
      }
    },
    /** 从回收站恢复后不知道哪些目录变了，清掉这个网盘的目录缓存，打开时重新加载 */
    invalidateDrive: (driveId: string) => dispatch({ type: "invalidateDrive", driveId }),
    /** 返回展开后的文件任务（文件夹会拆成逐个文件） */
    async download(driveId: string, files: DriveFile[], dir: string, share?: string) {
      const tasks = await api.startDownload(driveId, files, dir, share);
      dispatch({ type: "addTransfers", tasks });
      return tasks;
    },
    /** paths 是本地文件或文件夹；文件夹会先在网盘上建好，再拆成逐个文件上传 */
    async upload(driveId: string, parentFid: string, paths: string[]) {
      const tasks = await api.startUpload(driveId, parentFid, paths);
      dispatch({ type: "addTransfers", tasks });
      return tasks;
    },
    loadTransfers: async () => dispatch({ type: "addTransfers", tasks: await api.listTransfers() }),
    receiveTransfer(task: TransferTask) {
      if (removedTransfers.has(task.id)) return;
      dispatch({ type: "updateTransfer", task });
      if (task.direction === "upload" && task.status === "done" && task.parentFid) {
        refreshLater(task.driveId, task.parentFid);
      }
    },
    // 以下操作的结果由后端事件推送回来，这里只负责报错
    toggleTransfer(id: string) {
      api.toggleTransfer(id).catch(report("操作失败"));
    },
    pauseAll() {
      api.pauseAll().catch(report("暂停失败"));
    },
    resumeAll() {
      api.resumeAll().catch(report("开始失败"));
    },
    removeTransfer(id: string) {
      removedTransfers.add(id);
      dispatch({ type: "removeTransfer", id });
      api.removeTransfer(id).catch(report("移除任务失败"));
    },
    clearDone() {
      dispatch({ type: "clearDone" });
      api.clearDone().catch(report("清除失败"));
    },
    updateSettings: (patch: Partial<AppSettings>) => dispatch({ type: "updateSettings", patch }),
  };
}

type Actions = ReturnType<typeof createActions>;

function createStore(state: State, actions: Actions) {
  return {
    state,
    /** undefined 表示该目录还没加载过 */
    listChildren: (driveId: string, fid: string): DriveFile[] | undefined => state.tree[driveId]?.[fid],
    ...actions,
  };
}

export type AppStore = ReturnType<typeof createStore>;

const AppStoreContext = createContext<AppStore | null>(null);

export function AppStoreProvider({ children }: { children: ReactNode }) {
  const [state, dispatch] = useReducer(reducer, undefined, init);
  const stateRef = useRef(state);
  const actions = useMemo(() => createActions(dispatch, () => stateRef.current), []);

  useEffect(() => {
    stateRef.current = state;
  });

  useEffect(() => {
    api.listDrives().then(
      (drives) => dispatch({ type: "setDrives", drives }),
      (e: unknown) => {
        dispatch({ type: "setDrives", drives: [] });
        // 浏览器预览没有后端，不必提示
        if (e instanceof ApiError && e.code === "unsupported") return;
        toast.error("读取网盘列表失败", { description: errorMessage(e) });
      },
    );
  }, []);

  // 先订阅再拉取，避免漏掉两者之间的事件；页面刷新后也能拿回后端里的任务
  useEffect(() => {
    const unlisten = onTransferUpdate(actions.receiveTransfer);
    actions.loadTransfers().catch(() => {});
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, [actions]);

  useEffect(() => {
    api.setMaxConcurrent(state.settings.maxConcurrent).catch(() => {});
  }, [state.settings.maxConcurrent]);

  useEffect(() => {
    api.setConnections(state.settings.connections).catch(() => {});
  }, [state.settings.connections]);

  useEffect(() => {
    api.setSpeedLimit(state.settings.speedLimit).catch(() => {});
  }, [state.settings.speedLimit]);

  useEffect(() => {
    const window = state.settings.speedWindow;
    api
      .setSpeedWindow(window.enabled, window.start, window.end, window.kbPerSec)
      .catch(() => {});
  }, [state.settings.speedWindow]);

  // 传输从进行中变成完成 / 失败时发系统通知；窗口在前台时不打扰，启动时载入的旧任务也不算。
  // 同一批变化合成一条，免得一次传完几十个文件就弹几十条
  const lastStatus = useRef<Map<string, TransferTask["status"]> | null>(null);
  useEffect(() => {
    const prev = lastStatus.current;
    lastStatus.current = new Map(state.transfers.map((t) => [t.id, t.status]));
    if (!prev || !state.settings.notify || document.hasFocus()) return;
    const changed = state.transfers.filter((t) => {
      const before = prev.get(t.id);
      return before !== undefined && before !== t.status;
    });
    const done = changed.filter((t) => t.status === "done");
    const failed = changed.filter((t) => t.status === "failed");
    if (failed.length > 0) {
      const body = failed.length === 1 ? `${failed[0].name}：${failed[0].error ?? "未知原因"}` : `${failed.length} 个任务失败`;
      api.notify("传输失败", body).catch(() => {});
    }
    if (done.length > 0) {
      const verb = done.every((t) => t.direction === "upload") ? "上传" : done.every((t) => t.direction === "download") ? "下载" : "传输";
      const body = done.length === 1 ? done[0].name : `${done[0].name} 等 ${done.length} 个文件`;
      api.notify(`${verb}完成`, body).catch(() => {});
    }
  }, [state.transfers, state.settings.notify]);

  useEffect(() => {
    localStorage.setItem(SETTINGS_KEY, JSON.stringify(state.settings));
  }, [state.settings]);

  const store = useMemo(() => createStore(state, actions), [state, actions]);
  return <AppStoreContext.Provider value={store}>{children}</AppStoreContext.Provider>;
}

export function useAppStore(): AppStore {
  const store = useContext(AppStoreContext);
  if (!store) throw new Error("useAppStore must be used within AppStoreProvider");
  return store;
}
