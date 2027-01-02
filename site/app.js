(function () {
  'use strict';

  var root = document.documentElement;
  var themeToggle = document.getElementById('theme-toggle');
  var themeLabel = document.getElementById('theme-label');
  var themeColorMeta = document.querySelector('meta[name="theme-color"]');
  var metaDesc = document.querySelector('meta[name="description"]');
  var ogDesc = document.querySelector('meta[property="og:description"]');
  var langButtons = Array.prototype.slice.call(document.querySelectorAll('.lang-btn'));

  var rail = document.getElementById('scene-rail');
  var stagePanel = document.querySelector('.stage-visual');
  var stageFrame = document.getElementById('stage-frame');
  var stageImage = document.getElementById('stage-image');
  var mobileTitle = document.getElementById('mobile-scene-title');
  var mobileDesc = document.getElementById('mobile-scene-desc');

  var copyBtn = document.getElementById('copy-btn');
  var buildCmd = document.getElementById('build-cmd');
  var copyResetTimer = null;
  var copyState = 'idle';

  var lightbox = document.getElementById('lightbox');
  var lightboxImg = document.getElementById('lightbox-img');
  var lightboxTitle = document.getElementById('lightbox-title');
  var lightboxCounter = document.getElementById('lightbox-counter');
  var lightboxCaption = document.getElementById('lightbox-caption');
  var lightboxClose = document.getElementById('lightbox-close');
  var lightboxPrev = document.getElementById('lightbox-prev');
  var lightboxNext = document.getElementById('lightbox-next');

  var state = {
    theme: root.getAttribute('data-theme') === 'obsidian' ? 'obsidian' : 'ceramic',
    locale: root.getAttribute('data-locale') === 'en' ? 'en' : 'zh',
    scene: 0
  };

  var SCENES = [
    {
      key: 'welcome',
      zh: {
        title: '静候一念',
        desc: '不到 10 MB 单文件启动即达，极简界面一看就会。没有多如牛毛的配置与角色选择器，常驻托盘、热键随唤随走。',
        alt: 'Metis 欢迎页界面截图，展示圆形狐狸徽章、狐狸暗纹、以简驭繁随心而动标语与胶囊输入框'
      },
      en: {
        title: 'Waiting for a thought',
        desc: 'Under 10 MB as a single executable with an interface clear at a glance. No clutter of settings or persona pickers — quiet in the tray until summoned.',
        alt: 'Metis welcome screen screenshot showing the circular fox medallion, fox watermark, bilingual motto, and capsule composer'
      }
    },
    {
      key: 'conversation',
      zh: {
        title: '真实协作',
        desc: '填好模型即可自然上手。支持 @ 引用项目文件、原生 Markdown 表格与代码块，本地执行力直追重型编码 Agent。',
        alt: 'Metis 真实协作对话界面截图，包含 @ 文件引用、Markdown 对照表与代码块'
      },
      en: {
        title: 'Built for real work',
        desc: 'Natural from the moment you add a model. Reference workspace files with @ and read native Markdown tables and code blocks with real local execution power.',
        alt: 'Metis conversation screenshot with an @ file reference, a Markdown comparison table, and a fenced code block'
      }
    },
    {
      key: 'models',
      zh: {
        title: '开箱配好模型',
        desc: '除添加模型外无需折腾任何复杂配置。内置 DeepSeek、OpenAI、OpenRouter 与阿里云百炼预设，也支持任意 OpenAI 兼容端点。',
        alt: 'Metis 设置页模型标签截图，展示当前模型与 DeepSeek、OpenAI、OpenRouter 服务商列表'
      },
      en: {
        title: 'Add a model, ready to go',
        desc: 'No maze of settings — just pick a model and go. Built-in presets for DeepSeek, OpenAI, OpenRouter, and Alibaba Bailian, plus any custom OpenAI-compatible endpoint.',
        alt: 'Metis Models settings screenshot showing the active model and the DeepSeek, OpenAI, and OpenRouter provider list'
      }
    },
    {
      key: 'memory-skills',
      zh: {
        title: '拥抱主流技能习惯',
        desc: '原生兼容 ~/.agents/skills 公共技能库与 SOUL.md / MEMORY.md 习惯，支持检索与单技能启停，新手零门槛、老玩家零迁移成本。',
        alt: 'Metis 记忆与技能设置页截图，展示技能检索、分组筛选以及 Metis 专属技能与公共技能库列表'
      },
      en: {
        title: 'Native to mainstream habits',
        desc: 'Compatible out of the box with ~/.agents/skills, SOUL.md, and MEMORY.md, with search and per-skill toggles — effortless for newcomers and familiar to seasoned users.',
        alt: 'Metis Memory and Skills settings screenshot showing skill search, group filters, and private and shared skill lists'
      }
    },
    {
      key: 'mcp',
      zh: {
        title: '嫁接专业生态',
        desc: '秉承专业的事交给专业工具的分层理念，通过 MCP 主动对接 Magpie 等成熟基础设施，工具先发现、后逐项白名单授权。',
        alt: 'Metis MCP 设置页截图，展示已连接服务的工具授权比例、连接状态与启用开关'
      },
      en: {
        title: 'Layered MCP infrastructure',
        desc: 'Built on UNIX-style layering: bridge mature infrastructure like Magpie over MCP, discovering tools first and granting only what you allow.',
        alt: 'Metis MCP settings screenshot showing connected servers, authorized tool counts, and enable switches'
      }
    }
  ];

  var COPY = {
    zh: {
      'meta.title': 'Metis — 以简驭繁 随心而动',
      'meta.desc': 'Metis 是一款不到 10 MB 的单文件原生桌面 Agent（Rust + GPUI）：添加模型即可用，MIT 开源零遥测；秉承 UNIX 克制哲学，通过标准 SKILL.md 与 MCP 嫁接 Magpie 等专业生态。',
      'nav.aria': '主导航',
      'nav.showcase': '界面',
      'nav.capabilities': '能力',
      'nav.principles': '理念',
      'nav.quickstart': '开始使用',
      'theme.aria': '切换银白陶瓷与黑曜石主题',
      'theme.ceramic': '银白陶瓷',
      'theme.obsidian': '黑曜石',
      'hero.lead': '墨提斯（Μῆτις）代表顺势而为的实践智慧。以此为名，Metis 用不到 10 MB 的极简原生单文件替你卸下繁杂配置——只需添一个模型，让思考回归模型，让工具随唤随走。',
      'hero.ctaPrimary': '从源码构建',
      'hero.ctaSecondary': '查看界面',
      'showcase.title': '优雅克制，随用随走',
      'showcase.sub': '没有多如牛毛的配置项，也没有让人发怵的界面迷宫——极简布局一看就会，开箱就用。点击窗口放大细看，切换右上角主题即可对照双外观。',
      'stage.railLabel': '界面场景',
      'stage.frameAria': '放大查看当前场景截图',
      'stage.zoomHint': '点击窗口放大',
      'stage.compareHint': '右上角切换双主题',
      'capabilities.title': '为什么顺手',
      'cap.1.title': '不到 10 MB 单文件，小身材大能量',
      'cap.1.body': '无安装包、无 Electron 与脚本运行时，单个原生可执行文件双击即跑；以 4 个核心原语配合模型，释放堪比 Claude Code 与 Codex 的本地执行与协作能力。',
      'cap.2.title': '无繁杂配置，一看就会、开箱就用',
      'cap.2.body': '没有令人发怵的参数墙与多如牛毛的开关，除添加模型外无需折腾任何配置。极简界面让新手打开就会用，同时也自然兼容 <code>/</code> 命令、<code>@</code> 文件引用与剪贴板图片（<code>#图片1</code>）等主流习惯。',
      'cap.3.title': '常驻后台，随唤随走',
      'cap.3.body': '极低开销静默驻留托盘，按 <code>Alt + Shift + X</code> 随时呼出续聊、用完即隐不中断后台任务；支持流式排队、<code>Ctrl + Enter</code> 实时纠偏与历史提问原地修订。',
      'cap.4.title': '开源透明，无后门、无遥测',
      'cap.4.body': 'MIT 开源，基于 Rust 与 GPUI 的跨平台原生架构（首发 Windows，持续补齐 macOS / Linux）。零埋点、零遥测，绝不收集或上传任何用户数据，凭据仅存系统凭据库。',
      'cap.5.title': 'UNIX 哲学，主动嫁接专业生态',
      'cap.5.body': '克制有边界，只把桌面工具本身做好，不造封闭大平台。专业的事交给专业工具——通过标准 <code>SKILL.md</code> 与 MCP 主动对接 <a class="inline-link" href="https://usemagpie.ai/docs/zh/mcp-router" target="_blank" rel="noopener noreferrer">Magpie</a> 等成熟基础设施，工具逐项白名单授权。',
      'cap.6.title': '优雅克制，颜值与手感在线',
      'cap.6.body': 'G5 银白陶瓷与黑曜石双主题随系统切换，GPU 直绘丝滑响应，内置 CJK 标点避头尾与精准选区；<code>SOUL.md</code>、<code>MEMORY.md</code> 与 <code>memory/</code> 全部纯文本本地留存、支持一键撤销。',
      'principles.title': '秉承 UNIX 哲学：把推理还给模型，把边界留给宿主',
      'principles.sub': '只做好一件事，把复杂留给分层协作与开放生态，把确定性与隐私留给本地宿主。',
      'prin.1.title': '四原语内核',
      'prin.1.body': '冻结 <code>read_file</code>、<code>write_file</code>、<code>edit_file</code>、<code>shell</code> 四个通用原语，不为单一场景堆叠窄工具。工具面越克制，模型越能施展与顶级编码 Agent 同等的应变力。',
      'prin.2.title': '分层协作，拥抱主流习惯',
      'prin.2.body': '专业的事交给专业的工具。记忆是可读可编辑的 Markdown，技能是社区通用的 <code>SKILL.md</code>（直连 <code>~/.agents/skills</code>），外部服务经 MCP 交给 <a class="inline-link" href="https://usemagpie.ai/docs/zh/mcp-router" target="_blank" rel="noopener noreferrer">Magpie</a> 等基础设施统一路由，绝不绑架你的工作流。',
      'prin.3.title': '纯粹工具，隐私零妥协',
      'prin.3.body': '没有账号体系、没有云端中转、没有遥测上报。宿主只守住文件沙箱、系统凭据隔离与进程树回收，你的数据只存在于本机与你亲手配置的模型接口之间。',
      'quickstart.title': '获取不到 10 MB 的单文件程序',
      'quickstart.lead': '当前首发支持 Windows（跨平台持续演进中）。准备 <code>Rust 1.96.0</code> 与 PowerShell，执行右侧四行命令即可编出单一原生 <code>metis.exe</code>，无安装包、拷到任意位置双击即用。',
      'quickstart.note1': '首次打开只需点击右上角<strong>设置齿轮</strong>添加一个模型（内置 DeepSeek、OpenAI、OpenRouter、阿里云百炼预设），此外无需任何特别配置。',
      'quickstart.note2': '常驻系统托盘，按 <code>Alt + Shift + X</code> 随唤随走；隐藏不中断后台任务。',
      'quickstart.note3': '如需联网搜索、笔记或日历等扩展，可在「MCP」页按需挂载 <a class="inline-link" href="https://usemagpie.ai/docs/zh/mcp-router" target="_blank" rel="noopener noreferrer">Magpie</a> 等服务，并逐项勾选允许调用的工具。',
      'quickstart.note4': 'MIT 开源、无后门无遥测，API Key 与 MCP Token 仅写入 Windows Credential Manager，绝不收集上传用户数据。',
      'quickstart.copyAria': '复制构建命令',
      'quickstart.copy': '复制',
      'quickstart.copied': '已复制',
      'footer.credits': '基于 GPUI、yoagent、Agent Skills 与 MCP 构建',
      'lightbox.closeAria': '关闭大图预览',
      'lightbox.prev': '上一张',
      'lightbox.next': '下一张',
      'lightbox.prevAria': '上一场景（左方向键）',
      'lightbox.nextAria': '下一场景（右方向键）'
    },
    en: {
      'meta.title': 'Metis — Minimal harness, practical wisdom',
      'meta.desc': 'Metis is a single-file native desktop agent under 10 MB (Rust + GPUI): ready once you add a model, MIT open source with zero telemetry, and UNIX-style restraint bridging SKILL.md and MCP ecosystems like Magpie.',
      'nav.aria': 'Main navigation',
      'nav.showcase': 'Showcase',
      'nav.capabilities': 'Capabilities',
      'nav.principles': 'Principles',
      'nav.quickstart': 'Get started',
      'theme.aria': 'Toggle between Ceramic and Obsidian themes',
      'theme.ceramic': 'Ceramic',
      'theme.obsidian': 'Obsidian',
      'hero.lead': 'Mêtis (Μῆτις) stands for adaptive, practical wisdom. True to its name, Metis strips away configuration clutter into a minimal native binary under 10 MB — add a model, leave reasoning to it, and summon it whenever you need.',
      'hero.ctaPrimary': 'Build from source',
      'hero.ctaSecondary': 'Explore the UI',
      'showcase.title': 'Restrained by design, ready on call',
      'showcase.sub': 'No endless walls of settings, no intimidating control panels — a clean interface you understand at a glance and use right out of the box. Click the window to enlarge, or toggle the theme above to compare Ceramic and Obsidian.',
      'stage.railLabel': 'Interface scenes',
      'stage.frameAria': 'Enlarge current scene screenshot',
      'stage.zoomHint': 'Click window to enlarge',
      'stage.compareHint': 'Toggle theme at top right',
      'capabilities.title': 'Why it feels effortless',
      'cap.1.title': 'Under 10 MB, single-file power',
      'cap.1.body': 'No installer, no Electron, no script runtime — just one native binary. Four core primitives let the model deliver local execution and collaboration rivaling Claude Code and Codex.',
      'cap.2.title': 'Zero config bloat, clear at a glance',
      'cap.2.body': 'No overwhelming walls of knobs or endless tabs — nothing to tweak beyond adding a model. The minimal UI feels obvious on first sight for newcomers, while keeping familiar <code>/</code> commands, <code>@</code> file references, and clipboard images (<code>#图片1</code>).',
      'cap.3.title': 'Quiet in the tray, instant on call',
      'cap.3.body': 'Stays light in the background; press <code>Alt + Shift + X</code> to summon or dismiss without stopping running tasks. Supports queued prompts, <code>Ctrl + Enter</code> mid-run steering, and inline prompt revision.',
      'cap.4.title': 'Open source, zero telemetry',
      'cap.4.body': 'MIT-licensed native Rust + GPUI architecture built for cross-platform evolution (shipping on Windows first, with macOS and Linux ahead). No backdoors, no tracking, no data collection — credentials stay in the OS vault.',
      'cap.5.title': 'UNIX restraint, open ecosystem',
      'cap.5.body': 'Focused strictly on being a great desktop tool rather than a walled garden. Let specialists do their job — bridge mature infrastructure like <a class="inline-link" href="https://usemagpie.ai/docs/zh/mcp-router" target="_blank" rel="noopener noreferrer">Magpie</a> via standard <code>SKILL.md</code> and opt-in MCP allowlists.',
      'cap.6.title': 'Minimal craft, built to last',
      'cap.6.body': 'G5 Ceramic and Obsidian themes follow your OS with native GPU rendering, CJK kinsoku line breaking, and crisp text selection; <code>SOUL.md</code>, <code>MEMORY.md</code>, and <code>memory/</code> stay plain local Markdown with one-click undo.',
      'principles.title': 'UNIX discipline: reasoning to the model, boundaries to the host',
      'principles.sub': 'Do one thing well — delegate breadth to open standards and layered tools, and keep determinism and privacy firmly local.',
      'prin.1.title': 'A four-primitive core',
      'prin.1.body': 'Frozen to <code>read_file</code>, <code>write_file</code>, <code>edit_file</code>, and <code>shell</code> instead of piling up narrow tools. A restrained surface lets strong models reason freely and keeps every action auditable.',
      'prin.2.title': 'Layered tools, mainstream habits',
      'prin.2.body': 'Specialized work belongs to specialized tools. Memory stays plain Markdown, skills use open <code>SKILL.md</code> files (reading <code>~/.agents/skills</code> directly), and external services connect via MCP hubs like <a class="inline-link" href="https://usemagpie.ai/docs/zh/mcp-router" target="_blank" rel="noopener noreferrer">Magpie</a> — never locking in your workflow.',
      'prin.3.title': 'Pure tool, zero compromise on privacy',
      'prin.3.body': 'No accounts, no cloud relay, no telemetry. The host enforces filesystem boundaries, OS credential isolation, and child-process cleanup — your data travels only between your machine and the model endpoints you choose.',
      'quickstart.title': 'Build the single < 10 MB executable',
      'quickstart.lead': 'Shipping first on Windows (with cross-platform support on the roadmap). With <code>Rust 1.96.0</code> and PowerShell ready, four commands produce a single native <code>metis.exe</code> — no installer, place it anywhere and launch.',
      'quickstart.note1': 'On first launch, click the <strong>Settings gear</strong> at the top right to add a model (presets for DeepSeek, OpenAI, OpenRouter, and Alibaba Bailian included) — no other setup needed.',
      'quickstart.note2': 'Lives quietly in the system tray: press <code>Alt + Shift + X</code> to summon or dismiss, and hiding never interrupts background tasks.',
      'quickstart.note3': 'For web search, notes, calendars, and more, attach services like <a class="inline-link" href="https://usemagpie.ai/docs/zh/mcp-router" target="_blank" rel="noopener noreferrer">Magpie</a> on the MCP page and grant tools one by one.',
      'quickstart.note4': 'MIT open source with no backdoors or telemetry. API keys and MCP tokens live only in Windows Credential Manager — no user data is ever collected or uploaded.',
      'quickstart.copyAria': 'Copy build commands',
      'quickstart.copy': 'Copy',
      'quickstart.copied': 'Copied',
      'footer.credits': 'Built on GPUI, yoagent, Agent Skills, and MCP',
      'lightbox.closeAria': 'Close enlarged preview',
      'lightbox.prev': 'Previous',
      'lightbox.next': 'Next',
      'lightbox.prevAria': 'Previous scene (Left arrow)',
      'lightbox.nextAria': 'Next scene (Right arrow)'
    }
  };

  function t(key) {
    var dict = COPY[state.locale] || COPY.zh;
    return Object.prototype.hasOwnProperty.call(dict, key) ? dict[key] : (COPY.zh[key] || '');
  }

  function safeStore(key, value) {
    try { window.localStorage.setItem(key, value); } catch (e) { /* ignore */ }
  }

  function updateUrlParams() {
    try {
      var url = new URL(window.location.href);
      url.searchParams.set('theme', state.theme);
      url.searchParams.set('lang', state.locale);
      window.history.replaceState(null, '', url.pathname + url.search + url.hash);
    } catch (e) { /* ignore */ }
  }

  function imageSrc(sceneIndex) {
    return 'assets/' + SCENES[sceneIndex].key + '-' + state.theme + '.png';
  }

  function buildTabs() {
    rail.innerHTML = '';
    SCENES.forEach(function (scene, index) {
      var btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'scene-item';
      btn.setAttribute('role', 'tab');
      btn.id = 'scene-tab-' + index;
      btn.setAttribute('aria-controls', 'stage-panel');

      var titleSpan = document.createElement('span');
      titleSpan.className = 'scene-title';
      var descSpan = document.createElement('span');
      descSpan.className = 'scene-desc';
      btn.appendChild(titleSpan);
      btn.appendChild(descSpan);

      btn.addEventListener('click', function () { setScene(index); });
      btn.addEventListener('keydown', function (event) { onTabKeydown(event, index); });
      rail.appendChild(btn);
    });
  }

  function onTabKeydown(event, index) {
    var next = null;
    if (event.key === 'ArrowDown' || event.key === 'ArrowRight') {
      next = (index + 1) % SCENES.length;
    } else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') {
      next = (index - 1 + SCENES.length) % SCENES.length;
    } else if (event.key === 'Home') {
      next = 0;
    } else if (event.key === 'End') {
      next = SCENES.length - 1;
    }
    if (next !== null) {
      event.preventDefault();
      setScene(next);
      var tabs = rail.querySelectorAll('[role="tab"]');
      if (tabs[next]) tabs[next].focus();
    }
  }

  function refreshSceneUI() {
    var locale = state.locale;
    var tabs = rail.querySelectorAll('[role="tab"]');
    SCENES.forEach(function (scene, index) {
      var tab = tabs[index];
      if (!tab) return;
      var active = index === state.scene;
      tab.setAttribute('aria-selected', active ? 'true' : 'false');
      tab.setAttribute('tabindex', active ? '0' : '-1');
      tab.querySelector('.scene-title').textContent = scene[locale].title;
      tab.querySelector('.scene-desc').textContent = scene[locale].desc;
    });

    if (stagePanel) {
      stagePanel.setAttribute('aria-labelledby', 'scene-tab-' + state.scene);
    }
    stageImage.src = imageSrc(state.scene);
    stageImage.alt = SCENES[state.scene][locale].alt;
    stageFrame.setAttribute('aria-label', t('stage.frameAria') + (locale === 'zh' ? '：' : ': ') + SCENES[state.scene][locale].title);
    mobileTitle.textContent = SCENES[state.scene][locale].title;
    mobileDesc.textContent = SCENES[state.scene][locale].desc;
    updateRailFade();

    if (lightbox && lightbox.open) {
      syncLightbox();
    }
  }

  function updateRailFade() {
    if (!rail) return;
    var more = rail.scrollWidth - rail.scrollLeft - rail.clientWidth > 6;
    rail.classList.toggle('can-scroll-end', more);
  }

  rail.addEventListener('scroll', updateRailFade, { passive: true });
  window.addEventListener('resize', updateRailFade);

  function setScene(index) {
    state.scene = (index + SCENES.length) % SCENES.length;
    refreshSceneUI();
  }

  function syncLightbox() {
    var s = SCENES[state.scene];
    lightboxImg.src = imageSrc(state.scene);
    lightboxImg.alt = s[state.locale].alt;
    lightboxTitle.textContent = s[state.locale].title;
    lightboxCounter.textContent = (state.scene + 1) + ' / ' + SCENES.length;
    lightboxCaption.textContent = s[state.locale].desc;
  }

  function refreshCopyLabel() {
    copyBtn.textContent = copyState === 'copied' ? t('quickstart.copied') : t('quickstart.copy');
  }

  function refreshThemeUI() {
    root.setAttribute('data-theme', state.theme);
    themeLabel.textContent = state.theme === 'obsidian' ? t('theme.obsidian') : t('theme.ceramic');
    if (themeColorMeta) themeColorMeta.setAttribute('content', state.theme === 'obsidian' ? '#0D0F12' : '#F3F4F6');
  }

  function applyTheme(theme, persist) {
    state.theme = theme === 'obsidian' ? 'obsidian' : 'ceramic';
    refreshThemeUI();
    stageImage.src = imageSrc(state.scene);
    if (lightbox && lightbox.open) syncLightbox();
    if (persist) {
      safeStore('metis-site-theme', state.theme);
      updateUrlParams();
    }
  }

  function applyLocale(locale, persist) {
    state.locale = locale === 'en' ? 'en' : 'zh';
    root.setAttribute('data-locale', state.locale);
    root.setAttribute('lang', state.locale === 'zh' ? 'zh-CN' : 'en');
    document.title = t('meta.title');
    if (metaDesc) metaDesc.setAttribute('content', t('meta.desc'));
    if (ogDesc) ogDesc.setAttribute('content', t('meta.desc'));

    document.querySelectorAll('[data-i18n]').forEach(function (el) {
      el.textContent = t(el.getAttribute('data-i18n'));
    });
    document.querySelectorAll('[data-i18n-html]').forEach(function (el) {
      el.innerHTML = t(el.getAttribute('data-i18n-html'));
    });
    document.querySelectorAll('[data-i18n-aria]').forEach(function (el) {
      el.setAttribute('aria-label', t(el.getAttribute('data-i18n-aria')));
    });

    langButtons.forEach(function (btn) {
      btn.setAttribute('aria-pressed', btn.getAttribute('data-lang') === state.locale ? 'true' : 'false');
    });

    refreshThemeUI();
    refreshCopyLabel();
    refreshSceneUI();

    lightboxPrev.setAttribute('aria-label', t('lightbox.prevAria'));
    lightboxNext.setAttribute('aria-label', t('lightbox.nextAria'));
    lightbox.setAttribute('aria-label', t('stage.frameAria'));

    if (persist) {
      safeStore('metis-site-lang', state.locale);
      updateUrlParams();
    }
  }

  function legacyCopy(text) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.top = '-9999px';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    ta.setSelectionRange(0, ta.value.length);
    var ok = false;
    try { ok = document.execCommand('copy'); } catch (e) { ok = false; }
    document.body.removeChild(ta);
    return ok;
  }

  function handleCopy() {
    var text = buildCmd.textContent || '';
    function done(ok) {
      if (ok) {
        copyState = 'copied';
        refreshCopyLabel();
        if (copyResetTimer) clearTimeout(copyResetTimer);
        copyResetTimer = setTimeout(function () {
          copyState = 'idle';
          refreshCopyLabel();
        }, 1800);
      }
    }
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(function () {
        done(true);
      }).catch(function () {
        done(legacyCopy(text));
      });
    } else {
      done(legacyCopy(text));
    }
  }

  function openLightbox() {
    syncLightbox();
    if (typeof lightbox.showModal === 'function') {
      lightbox.showModal();
      document.body.classList.add('lb-open');
      lightboxClose.focus();
    }
  }

  themeToggle.addEventListener('click', function () {
    applyTheme(state.theme === 'obsidian' ? 'ceramic' : 'obsidian', true);
  });

  langButtons.forEach(function (btn) {
    btn.addEventListener('click', function () {
      applyLocale(btn.getAttribute('data-lang'), true);
    });
  });

  copyBtn.addEventListener('click', handleCopy);
  stageFrame.addEventListener('click', openLightbox);

  lightboxClose.addEventListener('click', function () { lightbox.close(); });
  lightboxPrev.addEventListener('click', function () { setScene(state.scene - 1); });
  lightboxNext.addEventListener('click', function () { setScene(state.scene + 1); });

  lightbox.addEventListener('keydown', function (event) {
    if (event.key === 'ArrowLeft') {
      event.preventDefault();
      setScene(state.scene - 1);
    } else if (event.key === 'ArrowRight') {
      event.preventDefault();
      setScene(state.scene + 1);
    }
  });

  lightbox.addEventListener('click', function (event) {
    if (!event.target.closest('.lb-panel')) {
      lightbox.close();
    }
  });

  lightbox.addEventListener('close', function () {
    document.body.classList.remove('lb-open');
    stageFrame.focus();
  });

  buildTabs();
  applyTheme(state.theme, false);
  applyLocale(state.locale, false);

  window.addEventListener('load', function () {
    SCENES.forEach(function (scene) {
      ['ceramic', 'obsidian'].forEach(function (theme) {
        var img = new Image();
        img.src = 'assets/' + scene.key + '-' + theme + '.png';
      });
    });
  });
})();
