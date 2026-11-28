import { useEffect, useState, type ReactNode } from "react";
import { Bot, Copy, Eye, EyeOff, Network, ShieldCheck, TriangleAlert } from "lucide-react";
import { toast } from "sonner";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import {
  api,
  errorMessage,
  type HubConfig,
  type HubKeys,
  type HubRole,
  type HubStatus,
  type McpCatalog,
} from "@/lib/api";
import { cn } from "@/lib/utils";

/** 代码块里显示的密钥占位；复制时换成真实密钥 */
const MASK = "••••••••";

function copy(text: string, what: string) {
  navigator.clipboard.writeText(text).then(
    () => toast.success(`已复制${what}`),
    (e: unknown) => toast.error("复制失败", { description: errorMessage(e) }),
  );
}

interface Step {
  title: string;
  /** 说明文字，可以没有代码 */
  text?: ReactNode;
  code?: string;
  /** 代码块标题，例如文件路径 */
  label?: string;
}

interface Client {
  id: string;
  name: string;
  summary: string;
  steps: Step[];
}

/** 各客户端的安装、连接步骤；key 是集中盘的访问密钥，运行时从系统凭据管理器读出 */
function clients(mcp: string, key: string): Client[] {
  const auth = `Bearer ${key}`;
  const local = /^http:\/\/(127\.0\.0\.1|localhost)[:/]/.test(mcp);
  const json = (value: unknown) => JSON.stringify(value, null, 2);
  const claudeAdd = `claude mcp add --transport http --scope user allpan ${mcp} --header "Authorization: ${auth}"`;
  return [
    {
      id: "codex",
      name: "Codex",
      summary: "OpenAI Codex CLI / IDE 插件，通过 config.toml 配置远程 MCP",
      steps: [
        { title: "安装 Codex CLI（需要 Node.js 18+）", code: "npm install -g @openai/codex" },
        {
          title: "把下面的内容追加到 Codex 配置文件",
          label: "Windows：%USERPROFILE%\\.codex\\config.toml macOS / Linux：~/.codex/config.toml",
          code: `[mcp_servers.allpan]\nurl = "${mcp}"\nhttp_headers = { Authorization = "${auth}" }`,
          text: "较旧版本的 Codex 不支持远程 MCP，请先升级；仍提示不支持时，在 config.toml 最上面加一行 experimental_use_rmcp_client = true。",
        },
        {
          title: "检查连接",
          code: "codex mcp list",
          text: "显示 allpan 即配置成功。进入 codex 后输入 /mcp 可以看到集中盘的工具，然后直接说“列出我集中盘里的网盘”试试。",
        },
      ],
    },
    {
      id: "claude-code",
      name: "Claude Code",
      summary: "Anthropic 的命令行编程助手，原生支持 HTTP 方式的 MCP",
      steps: [
        { title: "安装 Claude Code（需要 Node.js 18+）", code: "npm install -g @anthropic-ai/claude-code" },
        { title: "添加集中盘（--scope user 表示所有项目都能用）", code: claudeAdd },
        {
          title: "检查连接",
          code: "claude mcp list",
          text: (
            <>
              allpan 显示 ✓ Connected 即可。会话里输入 <code>/mcp</code> 查看工具；提示词模板以斜杠命令出现，例如{" "}
              <code>/mcp__allpan__organize_folder</code>。
            </>
          ),
        },
      ],
    },
    {
      id: "claude-desktop",
      name: "Claude Desktop",
      summary: "Claude 桌面应用：配置文件只支持本地命令，用 mcp-remote 桥接到集中盘",
      steps: [
        { title: "安装 Node.js 18+（mcp-remote 用 npx 自动下载，不用单独安装）", text: "到 nodejs.org 下载 LTS 版本即可。" },
        {
          title: "打开 Claude Desktop → 设置 → 开发者 → 编辑配置，把内容合并进去",
          label: "Windows：%APPDATA%\\Claude\\claude_desktop_config.json macOS：~/Library/Application Support/Claude/claude_desktop_config.json",
          code: json({
            mcpServers: {
              allpan: {
                command: "npx",
                args: ["-y", "mcp-remote", mcp, "--header", "Authorization:${ALLPAN_AUTH}", ...(local ? [] : ["--allow-http"])],
                env: { ALLPAN_AUTH: auth },
              },
            },
          }),
          text: "密钥放在 env 里是为了避开 Windows 下参数里带空格的问题。已有其他 mcpServers 时只把 allpan 这一项加进去。",
        },
        { title: "完全退出并重新打开 Claude Desktop", text: "输入框下方的工具图标里出现 allpan 即连接成功。" },
      ],
    },
    {
      id: "cursor",
      name: "Cursor",
      summary: "Cursor 编辑器，mcp.json 里直接填地址和请求头",
      steps: [
        {
          title: "打开 Cursor 设置 → MCP（Tools & Integrations）→ 添加，或直接编辑配置文件",
          label: "全局：%USERPROFILE%\\.cursor\\mcp.json（macOS / Linux：~/.cursor/mcp.json） 单个项目：项目根目录/.cursor/mcp.json",
          code: json({ mcpServers: { allpan: { url: mcp, headers: { Authorization: auth } } } }),
        },
        { title: "检查连接", text: "设置页里 allpan 前面变成绿点、列出工具数量即可；在 Agent 模式下对话就会自动调用。" },
      ],
    },
    {
      id: "deepseek",
      name: "DeepSeek",
      summary: "用 DeepSeek 模型驱动 Agent：接到 Claude Code，或任何支持 MCP 的客户端",
      steps: [
        {
          title: "准备 DeepSeek API Key",
          text: "在 platform.deepseek.com 申请 API Key，然后在系统环境变量里新建 DEEPSEEK_API_KEY，值填这个 Key，重新打开终端。下面的指令都从这个环境变量读取，不用把 Key 写进命令。",
        },
        {
          title: "方式一：让 Claude Code 使用 DeepSeek 模型（PowerShell）",
          text: "DeepSeek 提供兼容 Anthropic 的接口，把 Claude Code 指过去即可。macOS / Linux 用 export：export ANTHROPIC_AUTH_TOKEN=\"$DEEPSEEK_API_KEY\"，其余同理。",
          code: [
            `$env:ANTHROPIC_BASE_URL="https://api.deepseek.com/anthropic"`,
            `$env:ANTHROPIC_AUTH_TOKEN=$env:DEEPSEEK_API_KEY`,
            `$env:ANTHROPIC_MODEL="deepseek-chat"`,
            `$env:ANTHROPIC_SMALL_FAST_MODEL="deepseek-chat"`,
          ].join("\n"),
        },
        { title: "再添加集中盘，然后在同一个窗口运行 claude", code: `${claudeAdd}\nclaude` },
        {
          title: "方式二：其他支持 MCP 的客户端 / 自建 Agent（选 DeepSeek 作为模型）",
          text: "导入下面的通用配置。不同客户端字段名可能略有差别：地址叫 url 或 baseUrl，类型叫 http、streamable-http 或 streamableHttp，以客户端文档为准。",
          code: json({ mcpServers: { allpan: { type: "http", url: mcp, headers: { Authorization: auth } } } }),
        },
      ],
    },
    {
      id: "other",
      name: "通用 / 测试",
      summary: "任何支持 Streamable HTTP 的 MCP 客户端都可以接入",
      steps: [
        {
          title: "连接参数",
          code: `传输方式：Streamable HTTP（只用 POST，不需要 SSE）\n地址：${mcp}\n请求头：Authorization: ${auth}`,
        },
        {
          title: "用 PowerShell 测试（列出工具）",
          code: `Invoke-RestMethod -Method Post -Uri "${mcp}" -Headers @{ Authorization = "${auth}" } -ContentType "application/json" -Body '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ConvertTo-Json -Depth 8`,
        },
        {
          title: "用 curl 测试（macOS / Linux / Git Bash）",
          code: `curl -s ${mcp} -H "Authorization: ${auth}" -H "Content-Type: application/json" -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'`,
        },
      ],
    },
  ];
}

export function McpPage({ onOpenHub }: { onOpenHub: () => void }) {
  const [config, setConfig] = useState<HubConfig | null>(null);
  const [status, setStatus] = useState<HubStatus | null>(null);
  const [keys, setKeys] = useState<HubKeys | null>(null);
  const [catalog, setCatalog] = useState<McpCatalog | null>(null);
  const [role, setRole] = useState<HubRole>("reader");
  const [base, setBase] = useState("");
  const [reveal, setReveal] = useState(false);

  useEffect(() => {
    Promise.all([api.hubConfig(), api.hubStatus(), api.hubKeys(), api.hubMcpCatalog()]).then(
      ([c, s, k, m]) => {
        setConfig(c);
        setStatus(s);
        setKeys(k);
        setCatalog(m);
        // 关掉只读访问时只能给管理员密钥
        if (!c.readerEnabled) setRole("admin");
      },
      (e: unknown) => toast.error("读取集中盘信息失败", { description: errorMessage(e) }),
    );
  }, []);

  if (!config || !keys || !catalog) {
    return (
      <PageHeader>
        <h1 className="text-sm font-medium">AI 接入</h1>
      </PageHeader>
    );
  }

  const running = status?.running ?? false;
  const urls = status?.urls.length ? status.urls : [`http://127.0.0.1:${config.port}`];
  const chosen = urls.includes(base) ? base : urls[0];
  const mcp = `${chosen}/mcp`;
  const key = role === "admin" ? keys.adminKey : keys.readerKey;
  const list = clients(mcp, key);
  const shown = (code: string) => (reveal || !key ? code : code.split(key).join(MASK));
  const urlItems = urls.map((u) => ({ value: u, label: u.replace(/^http:\/\//, "") }));

  return (
    <>
      <PageHeader>
        <h1 className="text-sm font-medium">AI 接入</h1>
        <Badge
          className={cn(
            "ml-2",
            running ? "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400" : "bg-muted text-muted-foreground",
          )}
        >
          {running ? "MCP 可用" : "集中盘未启动"}
        </Badge>
      </PageHeader>
      <ScrollArea className="min-h-0 flex-1">
        <div className="mx-auto max-w-3xl space-y-7 px-6 py-8">
          <p className="px-1 text-xs leading-relaxed text-muted-foreground">
            集中盘内置了 MCP（Model Context Protocol）服务。把它接到 Codex、Claude、Cursor 或用 DeepSeek 驱动的 Agent
            里，AI 就能直接浏览、查找、读取、整理和分享你所有网盘里的文件。选好密钥和地址，复制对应客户端的指令即可。
          </p>

          {!running && (
            <div className="flex items-center gap-3 rounded-lg border border-amber-500/30 bg-amber-500/8 px-4 py-3 text-sm">
              <TriangleAlert className="size-4 shrink-0 text-amber-600" />
              <span className="flex-1">AI 客户端要连上集中盘服务才能用，请先启动集中盘。</span>
              <Button size="sm" variant="outline" onClick={onOpenHub}>
                <Network />
                去启动
              </Button>
            </div>
          )}

          <Section title="连接方式">
            <Row label="给 AI 用的密钥" description="只读密钥只能浏览、查找、读取；要让 AI 整理、删除、分享文件才选管理员密钥">
              <ToggleGroup
                value={[role]}
                onValueChange={(v) => v[0] && setRole(v[0] as HubRole)}
                variant="outline"
                size="sm"
                spacing={0}
              >
                <ToggleGroupItem value="reader" disabled={!config.readerEnabled}>
                  只读
                </ToggleGroupItem>
                <ToggleGroupItem value="admin">管理员</ToggleGroupItem>
              </ToggleGroup>
            </Row>
            <Row
              label="地址"
              description={
                urls.length > 1 ? "AI 客户端在本机用 127.0.0.1；在局域网其他电脑上用局域网地址" : "集中盘启动后会列出局域网地址"
              }
            >
              <Select items={urlItems} value={chosen} onValueChange={(v) => v && setBase(String(v))}>
                <SelectTrigger className="w-56">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {urlItems.map((item) => (
                    <SelectItem key={item.value} value={item.value}>
                      {item.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Row>
            <Row label="MCP 地址" description="Streamable HTTP，请求头带 Authorization: Bearer 密钥">
              <div className="flex items-center gap-2">
                <code className="rounded bg-muted px-2 py-1 font-mono text-xs">{mcp}</code>
                <Button size="icon-sm" variant="ghost" aria-label="复制 MCP 地址" onClick={() => copy(mcp, " MCP 地址")}>
                  <Copy />
                </Button>
              </div>
            </Row>
            <Row label="在指令里显示密钥" description="默认打码显示；不管显不显示，复制出去的都是完整密钥">
              <Button size="sm" variant="outline" onClick={() => setReveal(!reveal)}>
                {reveal ? <EyeOff /> : <Eye />}
                {reveal ? "隐藏" : "显示"}
              </Button>
            </Row>
          </Section>

          <section className="space-y-2.5">
            <h2 className="px-1 text-xs font-medium text-muted-foreground">安装与连接</h2>
            <Tabs defaultValue="codex">
              <TabsList className="w-full">
                {list.map((c) => (
                  <TabsTrigger key={c.id} value={c.id}>
                    {c.name}
                  </TabsTrigger>
                ))}
              </TabsList>
              {list.map((c) => (
                <TabsContent key={c.id} value={c.id} className="mt-2 space-y-4 rounded-xl border bg-card p-4">
                  <p className="text-xs text-muted-foreground">{c.summary}</p>
                  {c.steps.map((step, i) => (
                    <div key={step.title} className="space-y-2">
                      <h3 className="flex items-center gap-2 text-sm font-medium">
                        <span className="inline-flex size-5 shrink-0 items-center justify-center rounded-full bg-primary/10 text-[11px] text-primary">
                          {i + 1}
                        </span>
                        {step.title}
                      </h3>
                      {step.code && (
                        <Snippet label={step.label} code={shown(step.code)} onCopy={() => copy(step.code ?? "", "")} />
                      )}
                      {step.text && <p className="pl-7 text-xs leading-relaxed text-muted-foreground">{step.text}</p>}
                    </div>
                  ))}
                </TabsContent>
              ))}
            </Tabs>
          </section>

          <Section title="Agent 怎么工作">
            <div className="space-y-3 px-4 py-3 text-xs leading-relaxed text-muted-foreground">
              <p>
                你的 AI 客户端是宿主（Host），它内置的 MCP 客户端通过 HTTP 连到集中盘这个 MCP 服务器（Server）；集中盘再去调用各个网盘的接口。连接时集中盘会告诉 AI
                路径规则、当前权限和下面这套工作方式：
              </p>
              <ol className="grid gap-1.5 sm:grid-cols-5">
                {[
                  ["感知", "先查有哪些网盘、目录里有什么"],
                  ["规划", "多步操作先列出计划"],
                  ["确认", "删除、移动、覆盖、分享前先问你"],
                  ["执行", "调用工具完成操作"],
                  ["核对", "重新查看结果并汇报"],
                ].map(([title, text], i) => (
                  <li key={title} className="rounded-lg border bg-background p-2.5">
                    <span className="block text-sm font-medium text-foreground">
                      {i + 1}. {title}
                    </span>
                    {text}
                  </li>
                ))}
              </ol>
              <p className="flex items-start gap-1.5">
                <ShieldCheck className="mt-0.5 size-3.5 shrink-0 text-emerald-600" />
                权限在服务器端强制执行：用只读密钥连接时，修改类工具根本不会出现在 AI 的工具列表里，调用也会被拒绝。
              </p>
            </div>
          </Section>

          <Section title={`工具（${catalog.tools.length} 个）`}>
            {catalog.tools.map((t) => (
              <div key={t.name} className="flex items-start gap-3 px-4 py-2.5">
                <code className="mt-0.5 w-24 shrink-0 font-mono text-xs">{t.name}</code>
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-1.5 text-sm font-medium">
                    {t.title}
                    {t.admin ? (
                      <Badge className={cn("text-[10px]", t.destructive ? "bg-destructive/10 text-destructive" : "bg-primary/10 text-primary")}>
                        {t.destructive ? "管理员 · 不可撤销" : "管理员"}
                      </Badge>
                    ) : (
                      <Badge className="bg-muted text-[10px] text-muted-foreground">只读可用</Badge>
                    )}
                  </div>
                  <p className="text-xs leading-relaxed text-muted-foreground">{t.description}</p>
                </div>
              </div>
            ))}
          </Section>

          <Section title="提示词模板">
            <p className="px-4 pt-3 text-xs text-muted-foreground">
              支持 MCP 提示词的客户端（如 Claude Code 的斜杠命令）可以直接选用；不支持的客户端照着描述跟 AI 说也一样。
            </p>
            {catalog.prompts.map((p) => (
              <div key={p.name} className="flex items-start gap-3 px-4 py-2.5">
                <Bot className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
                <div className="min-w-0 flex-1">
                  <div className="text-sm font-medium">
                    {p.title} <code className="ml-1 font-mono text-[11px] font-normal text-muted-foreground">{p.name}</code>
                  </div>
                  <p className="text-xs leading-relaxed text-muted-foreground">{p.description}</p>
                </div>
              </div>
            ))}
          </Section>

          <p className="px-1 text-[11px] leading-relaxed text-muted-foreground">
            协议版本 {catalog.protocolVersion}（向下兼容 2024-11-05 起的版本）。集中盘密钥会写进 AI 客户端的配置文件，请不要把配置文件分享给别人；在集中盘页面重新生成密钥后，记得更新这里的配置。
          </p>
        </div>
      </ScrollArea>
    </>
  );
}

function Snippet({ label, code, onCopy }: { label?: string; code: string; onCopy: () => void }) {
  return (
    <div className="ml-7 overflow-hidden rounded-lg border bg-muted/40">
      <div className="flex items-center gap-2 border-b bg-muted/60 py-1 pr-1 pl-3">
        <span className="min-w-0 flex-1 truncate text-[11px] text-muted-foreground" title={label}>
          {label ?? ""}
        </span>
        <Button size="xs" variant="ghost" onClick={onCopy}>
          <Copy />
          复制
        </Button>
      </div>
      <pre className="overflow-x-auto px-3 py-2.5 font-mono text-xs leading-relaxed whitespace-pre">{code}</pre>
    </div>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="space-y-2.5">
      <h2 className="px-1 text-xs font-medium text-muted-foreground">{title}</h2>
      <div className="divide-y overflow-hidden rounded-xl border bg-card">{children}</div>
    </section>
  );
}

function Row({ label, description, children }: { label: string; description?: string; children: ReactNode }) {
  return (
    <div className="flex items-center justify-between gap-6 px-4 py-3">
      <div className="grid min-w-0 gap-0.5">
        <span className="text-sm font-medium">{label}</span>
        {description && <span className="text-xs leading-relaxed text-muted-foreground">{description}</span>}
      </div>
      <div className="shrink-0">{children}</div>
    </div>
  );
}
