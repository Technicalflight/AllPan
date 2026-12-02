import type { DriveKind } from "@/types/drive";

const GB = 1024 ** 3;

export interface CredentialField {
  key: string;
  label: string;
  placeholder?: string;
  help?: string;
  secret?: boolean;
  /** 可选字段：留空不校验也不进凭据（如 OneDrive 的区域、139 的 Cookie 备选） */
  optional?: boolean;
}

export interface DriveKindMeta {
  kind: DriveKind;
  label: string;
  /** 固定根目录 fid；null 表示由用户填写（本地磁盘） */
  rootFid: string | null;
  defaultTotal: number;
  fields: CredentialField[];
  /** 授权/接口在国内网络下需要代理才能访问（Google/Dropbox/Box） */
  needsProxy?: boolean;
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
      { key: "account", label: "账号", placeholder: "手机号", help: "密码登录走官网同款接口；也可以只填 Cookie" },
      { key: "password", label: "密码", secret: true },
      {
        key: "cookie",
        label: "Cookie",
        secret: true,
        optional: true,
        help: "密码登录或 Cookie 二选一；Cookie 方式要包含 authorization（yun.139.com 登录后 F12 复制）",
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
  tianyi: {
    kind: "tianyi",
    label: "天翼云盘",
    rootFid: "-11",
    defaultTotal: 0,
    fields: [
      { key: "account", label: "账号", placeholder: "手机号 / 邮箱 / 别名（189.cn 的天翼账号）" },
      { key: "password", label: "密码", secret: true },
    ],
  },
  onedrive: {
    kind: "onedrive",
    label: "OneDrive",
    rootFid: "root",
    defaultTotal: 5 * GB,
    fields: [
      {
        key: "refreshToken",
        label: "Refresh Token",
        secret: true,
        help: "一般用「授权登录」即可；手动粘贴令牌适合高级用户（个人版/企业版均可）",
      },
      {
        key: "region",
        label: "账号区域",
        placeholder: "global",
        optional: true,
        help: "世纪互联版（21Vianet）填 cn；国际版留空即可。授权登录只支持国际版",
      },
    ],
  },
  gdrive: {
    kind: "gdrive",
    label: "Google Drive",
    rootFid: "root",
    defaultTotal: 15 * GB,
    needsProxy: true,
    fields: [
      {
        key: "refreshToken",
        label: "Refresh Token",
        secret: true,
        help: "一般用「授权登录」即可；手动粘贴令牌适合高级用户",
      },
    ],
  },
  dropbox: {
    kind: "dropbox",
    label: "Dropbox",
    rootFid: "root",
    defaultTotal: 2 * GB,
    needsProxy: true,
    fields: [
      {
        key: "refreshToken",
        label: "Refresh Token",
        secret: true,
        help: "用「授权登录」即可（需系统代理可达 Dropbox）；手动粘贴令牌适合高级用户",
      },
    ],
  },
  box: {
    kind: "box",
    label: "Box",
    rootFid: "0",
    defaultTotal: 10 * GB,
    needsProxy: true,
    fields: [
      {
        key: "refreshToken",
        label: "Refresh Token",
        secret: true,
        help: "用「授权登录」即可（需系统代理可达 Box）；手动粘贴令牌适合高级用户",
      },
    ],
  },
  baiduopen: {
    kind: "baiduopen",
    label: "百度网盘（开放平台）",
    rootFid: "/",
    defaultTotal: 2048 * GB,
    fields: [
      { key: "appKey", label: "应用 API Key", help: "pan.baidu.com/union 注册应用后获得；回调地址填 http://localhost:53682/" },
      { key: "appSecret", label: "应用 Secret", secret: true },
      { key: "refreshToken", label: "Refresh Token", secret: true, optional: true, help: "已授权过可直接粘贴刷新令牌" },
    ],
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

/** 网盘品牌色：徽标色点、进度条等按品牌着色（侧栏图标用的是真实品牌 logo）。
 *  取值是各网盘官方主色的近似值，视觉用途、不参与任何逻辑 */
export const DRIVE_TINTS: Record<DriveKind, string> = {
  alipan: "#FF6A00",
  baidu: "#06A7FF",
  baiduopen: "#06A7FF",
  pan115: "#0E9D74",
  quark: "#5468FF",
  uc: "#FC4E41",
  pan123: "#2C65F2",
  lanzou: "#29A9E0",
  lanzouclassic: "#29A9E0",
  xunlei: "#2E6BE6",
  c139: "#00A0E9",
  guangya: "#F5A623",
  tianyi: "#E34D59",
  onedrive: "#0364B8",
  gdrive: "#1FA463",
  dropbox: "#0061FF",
  box: "#0061D5",
  webdav: "#8B5CF6",
  local: "#6B7280",
};

/** 按网盘类型显示名取品牌色；匹配不到回落中性灰 */
export function tintOfLabel(label: string): string {
  const kind = DRIVE_KIND_LIST.find((k) => k.label === label)?.kind;
  return kind ? DRIVE_TINTS[kind] : "#6B7280";
}
