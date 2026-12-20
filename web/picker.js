/* openidea-vim-picker 弹窗页面逻辑。
 *
 * 职责边界（设计稿 §3）：本页只做 DOM 渲染、按键转消息、分隔条拖拽；
 * 过滤、打分、排序、预览开窗、正则校验全部在 Rust 侧（src/session.rs）。
 * 协议字段与 src/proto.rs 一一对应，行号与偏移均为 0-based、UTF-16 code unit。
 * 页面 API 形态照 README "Web views" 与 fixtures 示例：onMessage 回调收文本、
 * 自行 JSON.parse；openidea.theme 为 { dark, vars }；弹窗页才有 openidea.dialog。
 */
(() => {
  "use strict";

  /* ---------- 常量 ---------- */

  // query 的防抖窗口（WASM 插件侧无定时器，防抖一律在页面，设计稿 §4.3：250ms）
  const QUERY_DEBOUNCE_MS = 250;
  // cursor 的防抖窗口（活动行连续移动合并，设计稿 §6/§7：150ms）
  const CURSOR_DEBOUNCE_MS = 150;
  // 左栏占比范围（与 Rust SPLIT_RANGE 一致；storage 记忆由 Rust 在 split 消息里完成）
  const SPLIT_MIN = 0.2;
  const SPLIT_MAX = 0.6;
  // 输入框占位文案随模式切换（七模式）
  const PLACEHOLDER = {
    grep: "输入正则开始搜索",
    files: "输入文件名模糊匹配",
    buffers: "输入文件名模糊匹配",
    lines: "输入关键词",
    diagnostics: "输入消息或路径过滤",
    symbols: "输入符号名",
    docsymbols: "输入符号名过滤",
  };
  // 标题行文案（输入框上方）：按模式给出 { title, desc }；grep 的 wholeWord
  // 与 diagnostics 的 scope（DIAG_FILE_DESC）是变体，renderHeadline 里拼
  const HEADLINE = {
    grep: { title: "全文搜索", desc: "在项目所有文件里按正则查找，Enter 打开匹配位置" },
    files: { title: "查找文件", desc: "按文件名模糊匹配，Enter 打开文件" },
    buffers: { title: "已打开编辑器", desc: "在当前打开的编辑器间切换，Enter 切过去、光标不动" },
    lines: { title: "当前文件行", desc: "在当前文件里按行模糊查找，Enter 跳到该行" },
    diagnostics: { title: "诊断", desc: "列出项目里的问题，Enter 跳到位置" },
    symbols: { title: "符号", desc: "在项目索引里按名称搜符号，Enter 跳到定义" },
    docsymbols: { title: "文档符号", desc: "当前文件的类 / 函数 / 方法等结构，Enter 跳到定义" },
  };
  // diagnostics 文件入口（init.scope="file"）的说明变体
  const DIAG_FILE_DESC = "列出当前文件里的问题，Enter 跳到位置";
  // Tab / Ctrl+g 只在这两个模式生效（其余模式拦下按键但不做任何事）
  const SPECIAL_MODES = new Set(["grep", "files"]);
  // 帮助浮层键位表（Ctrl+/ 打开；第三项为 true 的行仅 grep/files 显示；dt 列最宽 18em，键串过长要缩写避免折行）
  const KEYS = [
    ["Ctrl+j / Ctrl+k、↑ / ↓", "列表移动（循环）"],
    ["Enter", "打开"],
    ["Esc", "关闭（帮助浮层开着时先关浮层）"],
    ["Tab / Shift+Tab", "切 grep ⇄ files", true],
    ["Ctrl+g", "显示 / 隐藏隐藏文件", true],
    ["Ctrl+u / d / n / p / f / b", "预览滚动（半屏）"],
    ["Ctrl+↑ / Ctrl+↓", "查询历史"],
    ["Ctrl+/", "帮助"],
    ["单击 / 双击", "选中 / 打开"],
  ];
  // 模式入口键表（帮助浮层第二段）：编辑器聚焦时经 ~/.ideavimrc 生效的 leader
  // 映射，让人在弹窗里也能查"找文件是哪个键"；顺序与 rc / README 一致
  // [键, 模式名, 标识]：标识用于判定"当前"
  const ENTRIES = [
    ["<leader><leader>", "查找文件", "files"],
    ["<leader>/", "全文搜索", "grep"],
    ["<leader>,", "已打开编辑器", "buffers"],
    ["<leader>sw", "搜光标词 / 选区", "grep-word"],
    ["<leader>sb", "当前文件行", "lines"],
    ["<leader>ss", "文档符号", "docsymbols"],
    ["<leader>sd", "工作区诊断", "diag"],
    ["<leader>sD", "当前文件诊断", "diag-file"],
    ["<leader>sS", "符号", "symbols"],
    ["<leader>sR", "恢复上次弹窗", "resume"],
  ];
  // 看门狗阈值（真机验收 §4.1.1）：在途查询超 8s 无响应视为插件实例已丢失
  //（崩溃后宿主 1s 内重启新实例、无会话，在途查询永远无回应）；每 500ms 检查一次
  const WATCHDOG_MS = 8000;
  const WATCHDOG_TICK_MS = 500;
  // 诊断快照的第二发延迟（init 到达后立即与 1.5s 后各一次，§4.1.1）
  const DIAG_REPEAT_MS = 1500;

  /* ---------- 页面状态 ---------- */

  const state = {
    mode: "grep",       // 当前模式："grep" | "files" | "buffers" | "lines" | "diagnostics" | "symbols" | "docsymbols"
    showHidden: false,  // 隐藏文件开关（本地镜像；Ctrl+g 翻转并发 hidden 消息，仅 grep/files）
    wholeWord: false,   // 整词匹配开关（init 推来；标题行「· 整词」后缀）
    scope: "project",   // 诊断入口范围："project" | "file"（init 推来；标题行说明变体）
    history: [],        // 当前模式的查询历史（init 推来，最新在末尾）
    histIndex: null,    // 历史翻看当前位置；null = 不在翻看（输入框是自己的草稿）
    preCycle: null,     // 进入历史翻看前的输入框文本（Ctrl+↓ 翻回最新时恢复）
    resumeActive: null, // resume 时待恢复的活动行下标（首个 results 消费后清）
    note: "",           // 页脚附注（results.note，如"文件过大…"；下一条无 note 清除）
    seq: 0,             // 已发出的最大 query seq；results.seq 与之不等即过期丢弃
    items: [],          // 当前列表条目（results.items 原样）
    more: false,        // 结果被截断（页脚提示）
    filesTruncated: false, // find_files 达上限被宿主截断（init 推来，页脚提示）
    active: -1,         // 活动行下标，-1 表示无
    splitRatio: 0.4,    // 左栏占比（init / 拖拽更新）
    previewPath: null,  // 当前预览的相对路径；活动行换到同文件时可立即滚动
    inFlight: false,    // 已发出 query 且未收到匹配 seq 的 results / error（设计稿 §4.3）
    inFlightSince: null, // 置 inFlight 时的 performance.now()；看门狗超时判定用（§4.1.1）
    pendingText: null,  // 在途时到点的防抖文本；响应到达后立即补发（null = 无积压）
    lastSent: null,     // 最近一次实际发出的查询文本（补发去重用）
    helpKey: null,      // 帮助浮层上次渲染的内容键（mode|wholeWord|scope，L4）
  };

  /* ---------- DOM 引用 ---------- */

  const $ = (id) => document.getElementById(id);
  const input = $("query");
  const splitEl = $("split");
  const listPane = $("list-pane");
  const previewPane = $("preview-pane");
  const listEl = $("list");
  const listStatus = $("list-status");
  const splitter = $("splitter");
  const previewEl = $("preview");
  const previewStatus = $("preview-status");
  const hlTitle = $("hl-title"); // 标题行粗体模式名（模式说明，页面内渲染）
  const hlDesc = $("hl-desc");   // 标题行弱化说明
  const stCount = $("st-count");
  const stMore = $("st-more");
  const stHidden = $("st-hidden");
  const stNote = $("st-note"); // 页脚附注（results.note，warning 色）
  const stErr = $("st-err"); // 页脚错误槽位（红字）：有结果行时 error 不藏列表
  const helpEl = $("help");  // 帮助浮层（Ctrl+/ 切换，hidden 属性控制）

  /* ---------- 小工具 ---------- */

  // 向插件发一条 JSON 文本消息（页面 → 插件唯一通道）
  function send(msg) {
    openidea.postMessage(JSON.stringify(msg));
  }

  // 防抖：最后一次调用后 ms 毫秒才真正执行
  function debounce(fn, ms) {
    let timer = 0;
    return (...args) => {
      clearTimeout(timer);
      timer = setTimeout(() => fn(...args), ms);
    };
  }

  // 钳制到 [lo, hi]
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

  // 归并高亮区间：钳到文本长度、丢弃空区间、按起点排序并去掉重叠部分。
  // Rust 侧产物本就有序不重叠，这里只为渲染健壮。
  function mergeRanges(ranges, len) {
    const sorted = ranges
      .map((r) => [clamp(r[0], 0, len), clamp(r[1], 0, len)])
      .filter(([s, e]) => e > s)
      .sort((a, b) => a[0] - b[0]);
    const out = [];
    let last = 0; // 已被前一个区间消费到的下标
    for (const [s, e] of sorted) {
      const start = Math.max(s, last);
      if (start < e) {
        out.push([start, e]);
        last = e;
      }
    }
    return out;
  }

  // 把 text 按高亮区间切段追加到 parent：区间内包 .hl span，区间外用纯文本节点。
  // 全程 textContent / createTextNode，不用 innerHTML（结果文本不可信）；
  // String.slice 按 UTF-16 code unit 切，与协议下标语义一致（中文 / emoji 正确）。
  function appendHighlighted(parent, text, ranges) {
    let pos = 0;
    for (const [s, e] of mergeRanges(ranges, text.length)) {
      if (s > pos) parent.appendChild(document.createTextNode(text.slice(pos, s)));
      const span = document.createElement("span");
      span.className = "hl";
      span.textContent = text.slice(s, e);
      parent.appendChild(span);
      pos = e;
    }
    if (pos < text.length) parent.appendChild(document.createTextNode(text.slice(pos)));
  }

  /* ---------- 列表渲染 ---------- */

  // 列表状态层：空态 / 搜索中 / 错误三态共用；text 为空 = 隐藏状态层、露出列表。
  // kind："busy" 带转圈；"error" 红字；其他为普通提示。
  function setListStatus(text, kind) {
    listStatus.classList.toggle("busy", kind === "busy");
    listStatus.classList.toggle("err", kind === "error");
    // 重建内容：busy 先插转圈图标，字幕一律文本节点（不用 innerHTML）
    listStatus.replaceChildren();
    if (kind === "busy") {
      const spin = document.createElement("div");
      spin.className = "spin";
      listStatus.appendChild(spin);
    }
    listStatus.appendChild(document.createTextNode(text));
    const show = text !== "";
    listStatus.hidden = !show;
    listEl.hidden = show; // 状态层显示时藏起列表，避免旧结果透出
  }

  // 重建整份列表（maxResults 上限几百行，全量重建足够快）
  function renderList() {
    const frag = document.createDocumentFragment();
    for (let i = 0; i < state.items.length; i++) frag.appendChild(renderRow(state.items[i]));
    listEl.replaceChildren(frag);
  }

  // 一条结果行，按模式分两种形态：
  // - text == null（files / buffers）：路径即内容（hl 作用于路径），末尾附加
  //   flag（buffers 的 ● / 当前，非空才加）
  // - text != null（grep / lines / diagnostics / symbols）：[flag 带 tone class]
  //   + 匹配行文本（hl）+ kind 灰字（symbols，有则加）+ 右侧 loc
  //   ——loc 在 lines 模式只显示行号，其余为"路径:行号"（设计稿 §5）
  function renderRow(item) {
    const row = document.createElement("div");
    row.className = "row" + (item.text == null ? " file" : "");
    row.dataset.id = item.id;
    if (item.text == null) {
      // files / buffers 模式：路径即内容，正常前景色
      const loc = document.createElement("span");
      loc.className = "loc";
      appendHighlighted(loc, item.path, item.hl);
      row.appendChild(loc);
      if (item.flag) {
        const flag = document.createElement("span");
        // buffers 未保存的 ● 用 warning 色（R10：tone 由 Rust 随行下发）
        flag.className = "flag" + (item.tone ? " tone-" + item.tone : "");
        flag.textContent = item.flag;
        row.appendChild(flag);
      }
    } else {
      // 诊断 / 其余带文本模式：前缀符号按 severity 着色（tone 缺省不加 tone class）
      if (item.flag) {
        const flag = document.createElement("span");
        flag.className = "flag" + (item.tone ? " tone-" + item.tone : "");
        flag.textContent = item.flag;
        row.appendChild(flag);
      }
      // 匹配行文本占主位
      const txt = document.createElement("span");
      txt.className = "txt";
      appendHighlighted(txt, item.text, item.hl);
      row.appendChild(txt);
      // symbols 的类别名（class / method…），灰字弱化
      if (item.kind) {
        const kind = document.createElement("span");
        kind.className = "kind";
        kind.textContent = item.kind;
        row.appendChild(kind);
      }
      const loc = document.createElement("span");
      loc.className = "loc";
      // 行号展示 +1（协议 0-based）；lines / docsymbols 都是当前文件，只显示行号
      loc.textContent =
        state.mode === "lines" || state.mode === "docsymbols" ? String(item.line + 1) : item.path + ":" + (item.line + 1);
      row.appendChild(loc);
    }
    return row;
  }

  /* ---------- 活动行与预览联动 ---------- */

  let cursorTimer = 0;
  // 活动行 id → cursor 消息（150ms 防抖合并连续移动）
  function sendCursorSoon(id) {
    clearTimeout(cursorTimer);
    cursorTimer = setTimeout(() => send({ t: "cursor", id }), CURSOR_DEBOUNCE_MS);
  }
  // 取消排队中的 cursor（列表清空 / 更换时），防止 Rust 侧结果表已换后回"未知的结果 id"
  function cancelCursor() {
    clearTimeout(cursorTimer);
  }

  // 切换活动行：更新高亮、滚动可见、同文件预览立即滚动、150ms 后发 cursor
  function setActive(index) {
    state.active = index;
    const prev = listEl.querySelector(".row.active");
    if (prev) prev.classList.remove("active");
    if (index < 0) {
      cancelCursor();
      return;
    }
    const row = listEl.children[index];
    if (!row) return;
    row.classList.add("active");
    row.scrollIntoView({ block: "nearest" }); // 活动行保持可见
    const item = state.items[index];
    if (item) {
      // 已展示的就是该文件的预览 → 不等 Rust 回包，先滚到活动行位置
      if (state.previewPath === item.path && item.line != null) {
        scrollPreviewToLine(item.line);
      }
      sendCursorSoon(item.id);
    }
  }

  // 活动行上 / 下移一格（循环：末行 Ctrl+j 回首行、首行 Ctrl+k 到末行，Telescope 习惯）
  function moveActive(delta) {
    const len = state.items.length;
    if (len === 0) return;
    if (state.active === -1) {
      setActive(0);
      return;
    }
    setActive((state.active + delta + len) % len);
  }

  /* ---------- 预览渲染 ---------- */

  // 把预览滚到指定 0-based 文件行（居中显示）
  function scrollPreviewToLine(n) {
    const row = previewEl.querySelector('.pv-row[data-n="' + n + '"]');
    if (row) row.scrollIntoView({ block: "center" });
  }

  // 预览状态层：占位提示 / previewError 文案；text 为空 = 隐藏状态层、露出预览
  function setPreviewStatus(text, isErr) {
    previewStatus.classList.toggle("err", isErr === true);
    previewStatus.textContent = text;
    const show = text !== "";
    previewStatus.hidden = !show;
    previewEl.hidden = show; // 有状态（占位 / 错误）时藏起预览内容区
  }

  // 渲染预览：big 横幅（sticky 顶部）+ 行号 / 内容行，居中行标底色，按行套 hl
  function renderPreview(msg) {
    state.previewPath = msg.path;
    if (msg.lines.length === 0) {
      // 空文件：Rust 发 lines=[]，给一句明确提示而不是空白
      previewEl.replaceChildren();
      setPreviewStatus("（空文件）", false);
      return;
    }
    setPreviewStatus("");
    // hl 先按行分组一次，避免每行全量过滤
    const byLine = new Map();
    for (const h of msg.hl) {
      const arr = byLine.get(h.line);
      if (arr) arr.push([h.col, h.col + h.len]);
      else byLine.set(h.line, [[h.col, h.col + h.len]]);
    }
    const frag = document.createDocumentFragment();
    if (msg.big) {
      // 大文件只发了居中行附近的窗口
      const tip = document.createElement("div");
      tip.className = "pv-big";
      tip.textContent = "大文件，仅显示附近";
      frag.appendChild(tip);
    }
    for (let i = 0; i < msg.lines.length; i++) {
      const n = msg.first + i; // 该行在文件内的 0-based 行号
      const row = document.createElement("div");
      row.className = "pv-row" + (n === msg.line ? " center" : "");
      row.dataset.n = String(n);
      const ln = document.createElement("span");
      ln.className = "pv-ln";
      ln.textContent = String(n + 1); // 展示行号 +1
      const code = document.createElement("span");
      code.className = "pv-code";
      appendHighlighted(code, msg.lines[i], byLine.get(n) || []);
      row.append(ln, code);
      frag.appendChild(row);
    }
    previewEl.replaceChildren(frag);
    scrollPreviewToLine(msg.line); // 匹配行居中
  }

  /* ---------- 页脚 ---------- */

  // 标题行：粗体模式名 + 弱化说明（弹窗用途的页面内说明，宿主弹窗标题来自
  // 清单改不了）；grep 开整词在标题后拼「· 整词」，diagnostics 按 init.scope
  // 换说明（工作区 / 当前文件两个入口）
  function renderHeadline() {
    const head = HEADLINE[state.mode] || HEADLINE.grep;
    hlTitle.textContent = state.mode === "grep" && state.wholeWord
      ? head.title + " · 整词"
      : head.title;
    hlDesc.textContent = state.mode === "diagnostics" && state.scope === "file"
      ? DIAG_FILE_DESC
      : head.desc;
  }

  // 空列表文案（onInit 空态与 results 空列表共用）：有输入却无匹配 → 无匹配；
  // 无输入 → 模式引导语（diagnostics 无输入即"没有问题"，显示"无诊断"；
  // docsymbols 无法区分「无符号」与「语言服务器未就绪」，给可操作的提示）
  function emptyListText() {
    if (input.value !== "") return "无匹配";
    if (state.mode === "docsymbols") return "没有找到符号（语言服务器可能未就绪，稍后重试）";
    return state.mode === "diagnostics" ? "无诊断" : PLACEHOLDER[state.mode];
  }

  // 页脚一行：条数、截断提示、隐藏文件状态、附注（任一状态变化后调用）；
  // 标题行在此一并刷新——init / Tab 切模式 / hidden 回显都会走到
  function updateFooter() {
    stCount.textContent = state.items.length > 0 ? state.items.length + " 条" : "";
    // 截断提示两种来源：结果被 maxResults 截断（各模式通用），或 find_files
    // 达上限（filesTruncated——只在 grep / files 显示，其余模式不建文件索引，
    // 提示无意义）；「含隐藏文件」同样仅 grep / files（R8/L4 页脚按模式门控）
    const special = SPECIAL_MODES.has(state.mode);
    stMore.textContent = state.more
      ? "已显示 " + state.items.length + " 条，仍有更多，请细化关键词"
      : special && state.filesTruncated
        ? "文件列表已截断"
        : "";
    stHidden.textContent = special && state.showHidden ? "含隐藏文件" : "";
    stNote.textContent = state.note;
    renderHeadline();
    // 浮层可见且内容键变化才重渲染（L4）：results / hidden 回显不重建浮层
    //（内容溢出时整体重建会重置滚动位置）
    if (!helpEl.hidden && state.helpKey !== helpKeyOf()) renderHelp();
  }

  // 占位文案随模式
  function syncPlaceholder() {
    input.placeholder = PLACEHOLDER[state.mode];
  }

  /* ---------- 出站动作 ---------- */

  // 实际发出 query（seq 单调递增）并置在途位；转圈只在 inFlight 期间显示。
  // busy 消息与 results 同批到达（Rust 出站同批 post），转圈完全由页面本地
  // 驱动、忽略 busy。Rust 的 Views::handle 同步阻塞，同一时刻只允许一条
  // 在途查询（设计稿 §4.3）。
  function sendQuery(text = input.value) {
    cancelCursor(); // 新查询即重建结果表，取消排队中的 cursor（防迟到旧 id 撞新表）
    state.seq += 1;
    state.lastSent = text;
    state.inFlight = true;
    state.inFlightSince = performance.now(); // 看门狗起算点（§4.1.1）
    send({ t: "query", q: text, seq: state.seq });
    setListStatus("搜索中…", "busy");
  }

  // grep 空查询不发宿主（设计稿 §4.3）：本地清列表、显示占位、不置在途。
  // 本地 seq+1 让 Rust 可能按旧 seq 重发的 results（如 hidden 重过滤缓存）
  // 被当作过期丢弃，避免清空后的列表又弹回来。
  function clearForEmptyGrep() {
    cancelCursor();
    state.seq += 1;
    state.pendingText = null;
    state.items = [];
    state.more = false;
    state.active = -1;
    renderList();
    updateFooter();
    setListStatus(PLACEHOLDER.grep, "");
  }

  // 输入文本 → 实际动作：grep 空查询本地清空（不发宿主），其余发 query
  function dispatchQuery(text) {
    if (state.mode === "grep" && text === "") {
      clearForEmptyGrep();
    } else {
      sendQuery(text);
    }
  }

  // 250ms 防抖到点：在途时只记 pendingText 不发（Rust 消息排队会按序慢搜），
  // 等当前响应到达后在 flushPending 里立即补发（设计稿 §4.3）
  const scheduleQuery = debounce(() => {
    if (state.inFlight) {
      state.pendingText = input.value;
      return;
    }
    dispatchQuery(input.value);
  }, QUERY_DEBOUNCE_MS);

  // 查询响应到达（results / error）后调用：清在途位；有积压文本且与最近一次
  // 已发送文本不同 → 立即补发（不再防抖）
  function flushPending() {
    if (state.pendingText === null) return;
    const pending = state.pendingText;
    state.pendingText = null;
    if (pending !== state.lastSent) dispatchQuery(pending);
  }

  // Tab / Shift+Tab：grep ⇄ files（键位层保证只有这两个模式会调用本函数），
  // 保留输入框文本；占位与页脚同步后发 mode，再按新规则处理当前文本。mode
  // 消息本身不置在途；若已有查询在途，本轮文本记为 pending，由 Rust 对 mode
  // 重算的 results（seq 匹配）清位后立即补发。
  function switchMode() {
    cancelCursor(); // mode 切换重建结果表，取消排队中的 cursor（防迟到旧 id）
    state.mode = state.mode === "grep" ? "files" : "grep";
    syncPlaceholder();
    updateFooter();
    send({ t: "mode", mode: state.mode });
    if (state.inFlight) {
      state.pendingText = input.value;
    } else {
      dispatchQuery(input.value);
    }
  }

  // Ctrl+g：翻转隐藏文件开关，发 hidden 并同步页脚（Rust 会回显同值）
  function toggleHidden() {
    cancelCursor(); // 重过滤会换结果表，取消排队中的 cursor（防迟到旧 id）
    state.showHidden = !state.showHidden;
    send({ t: "hidden", on: state.showHidden });
    updateFooter();
  }

  // Enter：打开活动行；opened 到达后关弹窗，error 留在弹窗显示
  function openActive() {
    const item = state.items[state.active];
    if (!item) return;
    send({ t: "open", id: item.id });
  }

  // Ctrl+u / Ctrl+d / Ctrl+n / Ctrl+p / Ctrl+f / Ctrl+b：预览半屏滚动
  //（u / p / b 向上、d / n / f 向下；fzf-lua preview-down/up 习惯，设计稿 §4.1）
  function scrollPreviewHalf(dir) {
    previewEl.scrollTop += (dir * previewEl.clientHeight) / 2;
  }

  // 光标移到输入框末尾（历史条目替换文本后光标落在行首，补到末尾便于继续编辑）；
  // 程序赋值不触发 input 事件，这里只动光标也不会触发
  function moveCursorToEnd() {
    const len = input.value.length;
    input.setSelectionRange(len, len);
  }

  // Ctrl+↑：历史翻看上一条（页面本地，选条后走正常防抖 query）。首次进入时
  // 记住当前草稿（preCycle），翻到顶停在最旧一条
  function historyUp() {
    if (state.history.length === 0) return;
    if (state.histIndex === null) {
      state.preCycle = input.value;
      state.histIndex = state.history.length - 1; // 最新在末尾，从最新开始翻
    } else if (state.histIndex > 0) {
      state.histIndex -= 1;
    }
    input.value = state.history[state.histIndex];
    moveCursorToEnd();
    scheduleQuery();
  }

  // Ctrl+↓：历史翻看下一条；翻过最新一条后恢复进入翻看前的草稿
  function historyDown() {
    if (state.histIndex === null) return;
    if (state.histIndex < state.history.length - 1) {
      state.histIndex += 1;
      input.value = state.history[state.histIndex];
    } else {
      // 已到最新：退出翻看态，恢复草稿
      state.histIndex = null;
      input.value = state.preCycle;
    }
    moveCursorToEnd();
    scheduleQuery();
  }

  /* ---------- 帮助浮层 ---------- */

  // 打开时按列表区实际矩形定位（fixed 定位以视口为基准，与 rect 同坐标系）；
  // 只盖列表区，预览仍可见；窗口尺寸变化不跟随，重开即重定位
  function showHelp() {
    const r = listPane.getBoundingClientRect();
    helpEl.style.left = r.left + "px";
    helpEl.style.top = r.top + "px";
    helpEl.style.width = r.width + "px";
    helpEl.style.height = r.height + "px";
    helpEl.hidden = false;
  }

  // 当前会话对应的入口标识（ENTRIES 第三项）：grep 开整词归「搜光标词 / 选区」，
  // diagnostics 按 scope 分工作区 / 当前文件两入口；files / buffers / lines /
  // symbols / docsymbols 标识即模式名；resume 是动作不是弹窗内模式，永不匹配、
  // 不带「当前」
  function currentEntry() {
    if (state.mode === "grep") return state.wholeWord ? "grep-word" : "grep";
    if (state.mode === "diagnostics") return state.scope === "file" ? "diag-file" : "diag";
    return state.mode;
  }

  // 浮层内容的渲染键（L4）：「当前」入口标记只依赖模式 / 整词 / scope 三者，
  // 键未变就不重建浮层
  function helpKeyOf() {
    return state.mode + "|" + state.wholeWord + "|" + state.scope;
  }

  // 重建键位表：分两段——「弹窗内键位」按当前模式过滤（第三项为 true 的行仅
  // grep/files），「模式入口」固定 10 条 leader 键并给当前模式标「当前」。全程
  // textContent 渲染（帮助文案是常量，但规则不破——不用 innerHTML）
  function renderHelp() {
    const special = SPECIAL_MODES.has(state.mode);
    const frag = document.createDocumentFragment();
    // 第一段标题：弹窗内键位
    const t1 = document.createElement("div");
    t1.className = "help-title";
    t1.textContent = "弹窗内键位";
    frag.appendChild(t1);
    const dl = document.createElement("dl");
    for (const [keys, desc, specialOnly] of KEYS) {
      if (specialOnly && !special) continue;
      const dt = document.createElement("dt");
      dt.textContent = keys;
      const dd = document.createElement("dd");
      dd.textContent = desc;
      dl.append(dt, dd);
    }
    frag.appendChild(dl);
    // 第二段标题：模式入口（编辑器聚焦时按）
    const t2 = document.createElement("div");
    t2.className = "help-title";
    t2.textContent = "模式入口（编辑器聚焦时按）";
    frag.appendChild(t2);
    const cur = currentEntry();
    const entries = document.createElement("dl");
    for (const [keys, label, id] of ENTRIES) {
      const dt = document.createElement("dt");
      dt.textContent = keys;
      const dd = document.createElement("dd");
      dd.textContent = label;
      if (id === cur) {
        // 「当前」标记缀在模式名后，随模式 / 整词 / scope 变化重渲染
        const mark = document.createElement("span");
        mark.className = "cur";
        mark.textContent = "当前";
        dd.appendChild(mark);
      }
      entries.append(dt, dd);
    }
    frag.appendChild(entries);
    helpEl.replaceChildren(frag);
    state.helpKey = helpKeyOf(); // 记录渲染键（updateFooter 按需重渲染的依据）
  }

  // Ctrl+/：帮助浮层开关（打开浮层时列表仍可见；浮层开着时 Esc 先关浮层）
  function toggleHelp() {
    if (helpEl.hidden) {
      renderHelp(); // 打开时强制渲染（含最新键）
      showHelp();
    } else {
      helpEl.hidden = true;
    }
  }

  /* ---------- 入站消息 ---------- */

  // 诊断快照（§4.1.1）：init 到达后立即与 1.5s 后各发一次；Rust 以 Info 写
  // host::log（IDE 日志可查），用于定位主题 / 字体问题；插件不回复
  function sendDiag() {
    const theme = openidea.theme;
    send({
      t: "diag",
      dataTheme: document.documentElement.dataset.theme,
      themeDark: theme ? theme.dark : null,
      varCount: theme && theme.vars ? Object.keys(theme.vars).length : 0,
      bodyColor: getComputedStyle(document.body).color,
      bodyBg: getComputedStyle(document.body).backgroundColor,
      fontSize: getComputedStyle(document.body).fontSize,
      fontFamily: getComputedStyle(document.body).fontFamily,
      dpr: devicePixelRatio,
      size: [innerWidth, innerHeight],
    });
  }

  // init：设置模式 / 隐藏开关 / 诊断范围 / 分栏比例 / filesTruncated / 预填 q /
  // 整词 / 历史，并按 resume 与否决定是否重发当前查询。可重入（弹窗已开时再运行
  // 命令，Rust 不 reveal 直接重发 init，设计稿 §8）：重置本地状态——seq 不
  // 回退（保持单调递增，旧 results 仍按过期丢弃），列表、活动行、预览全清。
  function onInit(msg) {
    // 模式白名单：七模式之外的一律按 grep（防脏数据走丢 placeholder 等映射）
    state.mode = Object.prototype.hasOwnProperty.call(PLACEHOLDER, msg.mode) ? msg.mode : "grep";
    state.showHidden = msg.showHidden === true;
    state.filesTruncated = msg.filesTruncated === true;
    state.wholeWord = msg.wholeWord === true;
    // 诊断入口范围（init.scope）：仅 "file" 有别于缺省，其余一律按工作区入口
    state.scope = msg.scope === "file" ? "file" : "project";
    state.history = Array.isArray(msg.history) ? msg.history : [];
    state.histIndex = null; // 历史翻看复位：当前输入是新会话的草稿
    state.preCycle = null;
    // 预填 / 恢复查询（H1）：resume 按 msg.q 原样恢复（允许空串）；非 resume
    // 只有非空字符串才改写——其余情况保留输入框原值（看门狗重连、弹窗已开再
    // 运行命令时不丢用户正在输入的查询，v0.1.0 的自愈行为）
    if (msg.resume === true) {
      input.value = typeof msg.q === "string" ? msg.q : "";
    } else if (typeof msg.q === "string" && msg.q !== "") {
      input.value = msg.q;
    }
    applySplit(clamp(Number(msg.split) || 0.4, SPLIT_MIN, SPLIT_MAX));
    cancelCursor();
    // 重置查询门控（设计稿 §8：init 可在任意时刻到达）：在途查询属于被丢弃的
    // 旧会话、响应不会再来，不清位会让后续输入永远积压在 pendingText
    state.inFlight = false;
    state.inFlightSince = null; // 看门狗时间戳一并清（§4.1.1）
    state.pendingText = null;
    state.lastSent = null;
    state.items = [];
    state.more = false;
    state.active = -1;
    state.note = "";
    state.previewPath = null;
    renderList();
    // 空态文案：有输入显示无匹配（结果紧随其后到），无输入显示模式引导语；
    // 「搜索中…」只在 inFlight 期间显示（设计稿 §4.3），此处一律用引导语
    setListStatus(emptyListText(), "");
    previewEl.replaceChildren();
    setPreviewStatus("选择一条结果查看预览", false);
    syncPlaceholder();
    updateFooter();
    if (msg.resume === true) {
      // resume：Rust 紧接着推一条与关闭前相同的 results（seq 是会话旧值），
      // 页面不重发查询——活动行恢复交给那条 results（见 onResults 的放行逻辑）
      state.resumeActive = Number.isInteger(msg.active) ? msg.active : 0;
    } else {
      state.resumeActive = null;
      // 重连 / 重入收尾（§4.1.1）：非 resume 重发输入框当前查询完成自愈——
      // 输入框此时是「预填值（非空时）或被保留的用户查询」（H1：无 q 的 init
      // 不清空输入框）；grep 空查询经 dispatchQuery 走本地清空，不发宿主
      dispatchQuery(input.value);
    }
    // 随后发诊断快照（立即一次 + 1.5s 后一次，§4.1.1）
    sendDiag();
    setTimeout(sendDiag, DIAG_REPEAT_MS);
  }

  // results：过期 seq 丢弃（mode / hidden 的重发紧跟新 query，其 seq 必然更新，
  // mode 按原 seq 的重发会被随后的新 query 覆盖，无害）；渲染列表、活动行取
  // resume 待恢复下标（仅首条）或第一条，并（防抖）发 cursor
  function onResults(msg) {
    // resume 重放放行：Rust 重放的 results 带会话旧 seq，而 resume 主路径是
    // 全新弹窗页（本地 seq=0，弹窗复用时也可能更大），等值门控必然拦下；用
    // resumeActive 非空识别"resume init 之后紧随的那条重放"放行这一次，并把
    // 页面 seq 基准对齐到会话当前值——此后页面 query 的 seq 单调大于会话已
    // 接受值（Rust 只接受 seq >= session.seq），后续查询才能被正常响应
    const replay = state.resumeActive !== null;
    if (!replay && msg.seq !== state.seq) return;
    if (replay) state.seq = msg.seq;
    state.inFlight = false; // seq 匹配：本次查询响应到达，收在途位（设计稿 §4.3）
    state.inFlightSince = null;
    stErr.textContent = ""; // 下一条 results 到达即清除页脚错误槽位
    state.items = Array.isArray(msg.items) ? msg.items : [];
    state.more = msg.more === true;
    state.note = typeof msg.note === "string" ? msg.note : "";
    setListStatus("", "");
    renderList();
    // resume：恢复关闭前的活动行（空列表不留 active=0——R7/L3：重放空
    // results 时回 -1；越界时 setActive 自身兜底不选行）
    setActive(state.items.length > 0 ? (state.resumeActive ?? 0) : -1);
    state.resumeActive = null; // 只对 resume 后的首条 results 生效
    // 空列表的空态文案：无输入是模式引导语（diagnostics 为"无诊断"），有输入无结果是无匹配
    if (state.items.length === 0) {
      setListStatus(emptyListText(), "");
    }
    updateFooter();
    flushPending(); // 渲染完旧响应后再补发积压文本，转圈由新查询重新点亮
  }

  /* ---------- 主题 ---------- */

  // 把宿主主题写到 <html data-theme>：无变量的颜色（活动行 / 高亮 / 行号）按主题切换。
  // onThemeChange 的回参与 openidea.theme 同形（{ dark, vars }），防御式取值。
  function applyTheme(t) {
    const th = t && typeof t.dark === "boolean" ? t : openidea.theme;
    if (th && typeof th.dark === "boolean") {
      document.documentElement.dataset.theme = th.dark ? "dark" : "light";
    }
  }

  /* ---------- 分隔条拖拽 ---------- */

  // 应用左栏占比：flex-basis 写成 calc(r*100% - r*5px)，精确扣除分隔条自身宽度
  function applySplit(ratio) {
    state.splitRatio = clamp(ratio, SPLIT_MIN, SPLIT_MAX);
    listPane.style.flexBasis =
      "calc(" + (state.splitRatio * 100).toFixed(2) + "% - " +
      (state.splitRatio * 5).toFixed(2) + "px)";
  }

  let drag = null; // 拖拽中的容器 rect；null = 未在拖拽

  // 由鼠标 x 换算左栏占比（分隔条宽度不计入分母）
  function ratioFromX(x, rect) {
    const usable = rect.width - splitter.offsetWidth;
    return (x - rect.left - splitter.offsetWidth / 2) / usable;
  }

  // 按下：捕获指针、记录容器尺寸（拖拽期间窗口不变）
  splitter.addEventListener("pointerdown", (e) => {
    drag = splitEl.getBoundingClientRect();
    splitter.setPointerCapture(e.pointerId);
    splitter.classList.add("drag");
  });
  // 拖拽过程只实时改宽度；pointerup 才发一次 split 消息（Rust 写 storage）
  splitter.addEventListener("pointermove", (e) => {
    if (drag) applySplit(ratioFromX(e.clientX, drag));
  });
  // 松开：发一次 split{ratio}
  splitter.addEventListener("pointerup", () => {
    if (!drag) return;
    drag = null;
    splitter.classList.remove("drag");
    send({ t: "split", ratio: state.splitRatio });
  });
  // 拖拽被打断（如弹窗失焦）：收尾但不发消息
  splitter.addEventListener("pointercancel", () => {
    drag = null;
    splitter.classList.remove("drag");
  });

  /* ---------- 键位（window 级 keydown，冒泡阶段；处理的键 preventDefault；设计稿 §4.1/§4.1.1） ---------- */

  // 真机验收 §4.1.1：沙箱页禁止脚本自动聚焦，宿主 bridge 只把无修饰键的按键
  // 转给 autofocus 字段——挂在输入框上时，弹窗打开后输入框未聚焦的话 Ctrl+j
  // 等组合键直接落空（还会被当 IDE 快捷键转发）。改挂 window 后处理器先抢回
  // 焦点再分发；处理的键 preventDefault，宿主 bridge 据 defaultPrevented 不再
  // 转发给 IDE。
  window.addEventListener("keydown", (e) => {
    // 中文输入法组合期间（isComposing / keyCode 229）：上屏 Enter、选候选的
    // ↑↓ 一律交还 IME，不得当成命令（设计稿 §4，Safari 系上屏时 isComposing
    // 已为 false 但 keyCode 仍是 229，两个条件都要）
    if (e.isComposing || e.keyCode === 229) return;
    // 输入框未聚焦（鼠标刚点过列表 / 预览 / 宿主没送到）：先抢回焦点，组合键
    // 才直接生效；已在输入框上是空操作
    if (document.activeElement !== input) input.focus();
    // Esc：帮助浮层开着 → 先关浮层并拦截（宿主据 defaultPrevented 不关弹窗）；
    // 浮层没开 → 不拦截，交宿主关闭弹窗（README Dialogs）
    if (e.key === "Escape") {
      if (!helpEl.hidden) {
        e.preventDefault();
        helpEl.hidden = true;
      }
      return;
    }
    const plain = !e.ctrlKey && !e.metaKey && !e.altKey;   // 无修饰键
    const ctrlOnly = e.ctrlKey && !e.metaKey && !e.altKey; // 仅 Ctrl
    // Ctrl+字母统一小写比较（Caps Lock 下 e.key 是大写，toLowerCase 后仍生效）
    const k = e.key.toLowerCase();
    // Ctrl+n / Ctrl+p：预览下 / 上滚半屏（fzf-lua preview-down/up 习惯；不移动列表，设计稿 §4.1）
    if (ctrlOnly && (k === "n" || k === "p")) {
      e.preventDefault();
      scrollPreviewHalf(k === "n" ? 1 : -1);
      return;
    }
    // Ctrl+j / Ctrl+k：活动行下 / 上（Telescope insert 默认）
    if (ctrlOnly && (k === "j" || k === "k")) {
      e.preventDefault();
      moveActive(k === "j" ? 1 : -1);
      return;
    }
    // 方向键：同上
    if (plain && (e.key === "ArrowDown" || e.key === "ArrowUp")) {
      e.preventDefault();
      moveActive(e.key === "ArrowDown" ? 1 : -1);
      return;
    }
    // Enter（无修饰键）：打开活动行
    if (plain && e.key === "Enter") {
      e.preventDefault();
      openActive();
      return;
    }
    // Tab / Shift+Tab（无修饰键）：切模式——只在 grep / files 生效；其他模式
    // 拦下（不让宿主当 Tab 转发 / 不动焦点）但不做任何事
    if (plain && e.key === "Tab") {
      e.preventDefault();
      if (SPECIAL_MODES.has(state.mode)) switchMode();
      return;
    }
    // Ctrl+u / Ctrl+d：预览上 / 下滚半屏
    if (ctrlOnly && (k === "u" || k === "d")) {
      e.preventDefault();
      scrollPreviewHalf(k === "u" ? -1 : 1);
      return;
    }
    // Ctrl+f / Ctrl+b：预览下 / 上滚半屏（与 Ctrl+d / Ctrl+u 同量，设计稿 §5）
    if (ctrlOnly && (k === "f" || k === "b")) {
      e.preventDefault();
      scrollPreviewHalf(k === "f" ? 1 : -1);
      return;
    }
    // Ctrl+g：翻转隐藏文件开关——只在 grep / files 生效，其他模式只拦不放行
    if (ctrlOnly && k === "g") {
      e.preventDefault();
      if (SPECIAL_MODES.has(state.mode)) toggleHidden();
      return;
    }
    // Ctrl+↑ / Ctrl+↓：查询历史翻看（页面本地，选条后走防抖 query）
    if (ctrlOnly && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
      e.preventDefault();
      if (e.key === "ArrowUp") historyUp();
      else historyDown();
      return;
    }
    // Ctrl+/：帮助浮层开关
    if (ctrlOnly && k === "/") {
      e.preventDefault();
      toggleHelp();
      return;
    }
    // 其余按键交输入框正常输入
  }, false);

  // 鼠标不抢焦点（真机验收 §4.1.1）：列表 / 预览区 mousedown preventDefault，
  // 阻止默认的聚焦行为——点击后键盘焦点仍在输入框，C-j 等组合键继续可用；
  // 滚轮滚动不受影响，分隔条拖拽走自己的 pointer 事件
  listPane.addEventListener("mousedown", (e) => e.preventDefault());
  previewPane.addEventListener("mousedown", (e) => e.preventDefault());

  // 事件目标 → 列表行下标（click / dblclick 共用）：向上找 .row，再按子元素
  // 下标定位；点在列表空白处返回 -1
  function rowIndexFromEvent(e) {
    const row = e.target.closest(".row");
    if (!row) return -1;
    return Array.prototype.indexOf.call(listEl.children, row);
  }
  // 单击选中：委托在 #list 上，setActive 顺带（防抖）发 cursor
  listEl.addEventListener("click", (e) => {
    const index = rowIndexFromEvent(e);
    if (index >= 0) setActive(index);
  });
  // 双击打开：先选中再走与 Enter 相同的 openActive
  listEl.addEventListener("dblclick", (e) => {
    const index = rowIndexFromEvent(e);
    if (index >= 0) {
      setActive(index);
      openActive();
    }
  });

  // 输入变化 → 用户手动编辑即退出历史翻看态（下次 Ctrl+↑ 从最新一条开始），
  // 再防抖发 query；程序赋值 input.value 不触发 input 事件，无需额外标志
  input.addEventListener("input", () => {
    state.histIndex = null;
    scheduleQuery();
  });

  /* ---------- 入站分发与启动 ---------- */

  // 插件 → 页面：文本 JSON，逐条分发（回调收文本，自行解析）
  openidea.onMessage((text) => {
    let msg;
    try {
      msg = JSON.parse(text);
    } catch {
      return; // 非 JSON 文本忽略
    }
    if (!msg || typeof msg.t !== "string") return;
    switch (msg.t) {
      case "init":
        onInit(msg);
        break;
      case "busy":
        break; // 与 results 同批到达，转圈由页面本地驱动，忽略
      case "results":
        onResults(msg);
        break;
      case "preview":
        renderPreview(msg);
        break;
      case "previewError":
        // 读预览失败：清空预览区并显示原因
        state.previewPath = null;
        previewEl.replaceChildren();
        setPreviewStatus(msg.msg || "读取失败", true);
        break;
      case "error":
        // 列表区错误（正则错误 / 宿主错误 / 打开失败），弹窗保留：
        // 有结果行时**不藏列表**，错误放页脚红字槽位，用户仍能选别的结果；
        // 无结果行时才在列表区红字显示
        // error 无 seq 可比对：Rust 对消息串行处理，到达的 error 只可能对应
        // 当前在途查询（或与查询无关的 open 失败——无在途时清位是空操作），
        // 清位让后续输入能继续发出
        state.inFlight = false;
        state.inFlightSince = null;
        if (state.items.length > 0) {
          stErr.textContent = msg.msg || "错误";
        } else {
          setListStatus(msg.msg || "错误", "error");
        }
        flushPending(); // 先展示错误再补发积压文本，转圈/状态由新查询接管
        break;
      case "hidden":
        // Rust 回显开关状态
        state.showHidden = msg.on === true;
        updateFooter();
        break;
      case "opened":
        // open 成功回执：关闭弹窗
        openidea.dialog.close();
        break;
    }
  });

  /* ---------- 启动 ---------- */

  applyTheme(openidea.theme);
  openidea.onThemeChange(applyTheme);
  // 页面就绪：插件回 init（files 模式还会直接推首批 results，seq 从 0 起）。
  // ready 带 mode（N10）：无会话时 Rust 据此按正确模式重建（看门狗重连同款路径）
  send({ t: "ready", mode: state.mode });

  // 看门狗（N8 / §4.1.1）：在途查询超 WATCHDOG_MS 无响应视为插件实例已丢失
  //（崩溃后宿主 1s 内重启新实例、无会话，在途查询永远无回应 →「一直搜索中」）。
  // 清在途位与积压文本，页脚红字提示后重发 ready{mode}：Rust 无会话时按 mode
  // 重建并回 init + 首批 results，onInit 重置状态并重发当前查询完成自愈。
  setInterval(() => {
    if (!state.inFlight) return;
    if (performance.now() - state.inFlightSince <= WATCHDOG_MS) return;
    state.inFlight = false;
    state.inFlightSince = null;
    state.pendingText = null;
    // 先清掉「搜索中…」转圈：init 回来前列表区不能一直转圈；grep 模式且
    // 输入为空时直接显示占位引导语，其余空态文案由 onInit/results 接管
    setListStatus(state.mode === "grep" && input.value === "" ? PLACEHOLDER.grep : "", "");
    stErr.textContent = "插件无响应，已重新连接";
    send({ t: "ready", mode: state.mode });
  }, WATCHDOG_TICK_MS);
})();
