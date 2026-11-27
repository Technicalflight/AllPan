import type { DriveKind } from "@/types/drive";

const GB = 1024 ** 3;

export interface CredentialField {
  key: string;
  label: string;
  placeholder?: string;
  help?: string;
  secret?: boolean;
}

export interface DriveKindMeta {
  kind: DriveKind;
  label: string;
  /** 固定根目录 fid；null 表示由用户填写（本地磁盘） */
  rootFid: string | null;
  defaultTotal: number;
  fields: CredentialField[];
}

// 凭据字段参照 fundrive 各驱动 login() 所需参数
export const DRIVE_KINDS: Record<DriveKind, DriveKindMeta> = {
  alipan: {
    kind: "alipan",
    label: "阿里云盘",
    rootFid: "root",
    defaultTotal: 100 * GB,
    fields: [
      {
        key: "refreshToken",
        label: "Refresh Token",
        secret: true,
        help: "已登录的阿里云盘网页版中，按 F12 打开控制台，执行 JSON.parse(localStorage.token).refresh_token 获取",
      },
    ],
  },
  baidu: {
    kind: "baidu",
    label: "百度网盘",
    rootFid: "/",
    defaultTotal: 2048 * GB,
    fields: [
      {
        key: "cookie",
        label: "Cookie",
        secret: true,
        help: "登录 pan.baidu.com 后按 F12 打开「网络」，刷新页面，点开任意一个 pan.baidu.com 的请求，复制请求标头里 Cookie 的整行值",
      },
    ],
  },
  pan115: {
    kind: "pan115",
    label: "115 网盘",
    rootFid: "0",
    defaultTotal: 500 * GB,
    fields: [
      { key: "cookie", label: "Cookie", secret: true, help: "包含 UID、CID、SEID 的完整 Cookie" },
    ],
  },
  quark: {
    kind: "quark",
    label: "夸克网盘",
    rootFid: "0",
    defaultTotal: 10 * GB,
    fields: [
      {
        key: "cookie",
        label: "Cookie",
        secret: true,
        help: "登录 pan.quark.cn 后按 F12 打开「网络」，刷新页面，点开任意一个请求，复制请求标头里 Cookie 的整行值",
      },
    ],
  },
  uc: {
    kind: "uc",
    label: "UC 网盘",
    rootFid: "0",
    defaultTotal: 10 * GB,
    fields: [
      {
        key: "cookie",
        label: "Cookie",
        secret: true,
        help: "登录 drive.uc.cn 后按 F12 打开「网络」，刷新页面，点开任意一个请求，复制请求标头里 Cookie 的整行值",
      },
    ],
  },
  pan123: {
    kind: "pan123",
    label: "123 云盘",
    rootFid: "0",
    defaultTotal: 100 * GB,
    fields: [
      { key: "account", label: "账号", placeholder: "手机号或邮箱" },
      { key: "password", label: "密码", secret: true },
    ],
  },
  lanzou: {
    kind: "lanzou",
    label: "蓝奏云",
    rootFid: "d-1",
    defaultTotal: 10 * GB,
    fields: [
      // 走的是优享版接口，经典版（lanzou.com）账号登不上
      { key: "account", label: "账号", placeholder: "优享版（ilanzou.com）的手机号或邮箱" },
      { key: "password", label: "密码", secret: true },
    ],
  },
  lanzouclassic: {
    kind: "lanzouclassic",
    label: "蓝奏云经典版",
    rootFid: "-1",
    // 经典版没有容量接口
    defaultTotal: 0,
    // 和 123 云盘一样是账号 + 密码（在 lanzou.com / woozooo.com 登录用的那个）
    get fields() {
      return DRIVE_KINDS.pan123.fields;
    },
  },
  xunlei: {
    kind: "xunlei",
    label: "迅雷云盘",
    rootFid: "0",
    defaultTotal: 100 * GB,
    fields: [
      { key: "account", label: "账号", placeholder: "手机号或邮箱" },
      { key: "password", label: "密码", secret: true },
    ],
  },
  c139: {
    kind: "c139",
    label: "移动云盘",
    rootFid: "/",
    defaultTotal: 0,
    fields: [
      {
        key: "cookie",
        label: "Cookie",
        secret: true,
        help: "登录 yun.139.com 后按 F12 打开「网络」，刷新页面，点开任意一个请求，复制请求标头里 Cookie 的整行值（必须包含 authorization）",
      },
    ],
  },
  guangya: {
    kind: "guangya",
    label: "光鸭云盘",
    rootFid: "root",
    defaultTotal: 0,
    // 和迅雷一样是账号 + 密码，也可以用验证码登录；直接复用迅雷的字段定义
    get fields() {
      return DRIVE_KINDS.xunlei.fields;
    },
  },
  webdav: {
    kind: "webdav",
    label: "WebDAV",
    rootFid: "/",
    defaultTotal: 0,
    fields: [
      {
        key: "url",
        label: "服务器地址",
        placeholder: "例如 https://dav.jianguoyun.com/dav/",
        help: "坚果云、Nextcloud、AList、群晖等 NAS 都支持 WebDAV；坚果云要在「账户信息 → 安全选项」里生成应用密码",
      },
      { key: "username", label: "用户名" },
      { key: "password", label: "密码", secret: true },
    ],
  },
  local: {
    kind: "local",
    label: "本地磁盘",
    rootFid: null,
    defaultTotal: 512 * GB,
    fields: [{ key: "rootPath", label: "根目录", placeholder: "例如 D:\\Data" }],
  },
};

export const DRIVE_KIND_LIST = Object.values(DRIVE_KINDS);
