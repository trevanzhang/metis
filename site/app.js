(function () {
  'use strict';

  var root = document.documentElement;
  var themeToggle = document.getElementById('theme-toggle');
  var themeLabel = document.getElementById('theme-label');
  var themeColorMeta = document.querySelector('meta[name="theme-color"]');
  var metaDesc = document.querySelector('meta[name="description"]');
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
        desc: '干净的欢迎画布，一张胶囊输入框即可开始。工作区与访问模式都在手边，不先用配置淹没你。',
        alt: 'Metis 欢迎页界面截图，展示圆形狐狸徽章、狐狸暗纹、以简驭繁随心而动标语与胶囊输入框'
      },
      en: {
        title: 'Waiting for a thought',
        desc: 'A quiet starting canvas with a single capsule composer. Workspace and access mode sit close at hand without burying you in settings.',
        alt: 'Metis welcome screen screenshot showing the circular fox medallion, fox watermark, bilingual motto, and capsule composer'
      }
    },
    {
      key: 'conversation',
      zh: {
        title: '真实协作',
        desc: '引用项目文件梳理架构与访问边界，Markdown 表格与代码块原生排版，依据与结论同屏可读。',
        alt: 'Metis 真实协作对话界面截图，包含 @ 文件引用、Markdown 对照表与代码块'
      },
      en: {
        title: 'Built for real work',
        desc: 'Trace architecture and boundaries with @ file references. Native Markdown tables and fenced code keep evidence and conclusions legible together.',
        alt: 'Metis conversation screenshot with an @ file reference, a Markdown comparison table, and a fenced code block'
      }
    },
    {
      key: 'models',
      zh: {
        title: '模型与服务商',
        desc: '内置 DeepSeek、OpenAI、OpenRouter 与阿里云百炼预设，也支持自定义 OpenAI 兼容端点，按服务商组织模型。',
        alt: 'Metis 设置页模型标签截图，展示当前模型与 DeepSeek、OpenAI、OpenRouter 服务商列表'
      },
      en: {
        title: 'Models and providers',
        desc: 'Built-in presets for DeepSeek, OpenAI, OpenRouter, and Alibaba Bailian, plus custom OpenAI-compatible endpoints, organized by provider.',
        alt: 'Metis Models settings screenshot showing the active model and the DeepSeek, OpenAI, and OpenRouter provider list'
      }
    },
    {
      key: 'memory-skills',
      zh: {
        title: '分层记忆与技能',
        desc: '专属技能与公共技能库分层呈现，支持即时检索、来源筛选与单个技能开关，停用项一目了然。',
        alt: 'Metis 记忆与技能设置页截图，展示技能检索、分组筛选以及 Metis 专属技能与公共技能库列表'
      },
      en: {
        title: 'Layered memory and skills',
        desc: 'Private and shared skill libraries side by side, with instant search, source filters, and per-skill toggles that keep disabled items obvious.',
        alt: 'Metis Memory and Skills settings screenshot showing skill search, group filters, and private and shared skill lists'
      }
    },
    {
      key: 'mcp',
      zh: {
        title: 'MCP 工具白名单',
        desc: '多服务连接状态实时可见，工具先发现、再逐个勾选授权，不默认放行整库工具。',
        alt: 'Metis MCP 设置页截图，展示已连接服务的工具授权比例、连接状态与启用开关'
      },
      en: {
        title: 'MCP tool allowlists',
        desc: 'Live connection status for multiple Streamable HTTP servers, with tools discovered first and authorized individually — never whole catalogs by default.',
        alt: 'Metis MCP settings screenshot showing connected servers, authorized tool counts, and enable switches'
      }
    }
  ];

  var COPY = {
    zh: {
      'meta.title': 'Metis — 以简驭繁 随心而动',
      'meta.desc': 'Metis 是一款极简原生 Windows 桌面 Agent（Rust + GPUI）：4 个冻结内核原语、文件优先的记忆与技能、按需勾选的多服务 MCP 白名单与双主题界面。',
      'nav.aria': '主导航',
      'nav.showcase': '界面',
      'nav.capabilities': '能力',
      'nav.principles': '理念',
      'nav.quickstart': '开始使用',
      'theme.aria': '切换银白陶瓷与黑曜石主题',
      'theme.ceramic': '银白陶瓷',
      'theme.obsidian': '黑曜石',
      'hero.lead': '只留 4 个内核原语，扩展交给标准 SKILL.md 和 MCP。Metis 是安静的 Windows 原生 Agent：懂中文排版，守安全边界，不替模型做决定。',
      'hero.ctaPrimary': '从源码构建',
      'hero.ctaSecondary': '查看界面',
      'showcase.title': '界面，如其所是',
      'showcase.sub': '点击窗口可放大细看；切换右上角主题，即可在银白陶瓷与黑曜石之间现场对照。',
      'stage.railLabel': '界面场景',
      'stage.frameAria': '放大查看当前场景截图',
      'stage.zoomHint': '点击窗口放大',
      'stage.compareHint': '右上角切换双主题',
      'capabilities.title': '顺手于细节',
      'cap.1.title': '逐会话工作区与 <code>@</code> 引用',
      'cap.1.body': '每个会话独立绑定工作目录；输入 <code>@</code> 即时检索项目文件，支持拖入外部文本与剪贴板图片（<code>#图片1</code>）。',
      'cap.2.title': '内联修订与流式排队',
      'cap.2.body': '运行中继续输入自动排队，或按 <code>Ctrl + Enter</code> 实时纠偏；任意历史提问支持原地编辑并重新生成。',
      'cap.3.title': '分层记忆与一键撤销',
      'cap.3.body': '<code>SOUL.md</code>、<code>MEMORY.md</code> 与 <code>memory/</code> 专题全部纯 Markdown 存储，宿主提供脱敏、防误删与行级撤销历史。',
      'cap.4.title': '渐进披露技能目录',
      'cap.4.body': '原生兼容 <code>~/.agents/skills</code> 与 <code>~/.metis/skills</code>，按需加载不占上下文；设置页支持检索与单技能即时启停。',
      'cap.5.title': '多服务 MCP 白名单',
      'cap.5.body': '支持多个 Streamable HTTP 服务，工具先发现、后按需勾选授权；Bearer Token 仅存 Windows Credential Manager。',
      'cap.6.title': '双主题与中文排版细节',
      'cap.6.body': '自动跟随系统切换 Ceramic 与 Obsidian，内置 CJK 避头尾折行与精准文本选区，全局热键呼出不打断心流。',
      'principles.title': '把推理还给模型，把边界留给宿主',
      'principles.sub': '能力不断扩展，但内核保持克制。少一层编排魔法，多一份可预期的确定性。',
      'prin.1.title': '四原语内核',
      'prin.1.body': '<code>read_file</code>、<code>write_file</code>、<code>edit_file</code>、<code>shell</code> 四个通用原语覆盖真实工作流，不再为每个场景堆叠专用工具。工具面越窄，模型的选择越笃定，审计的边界也越清晰。',
      'prin.2.title': '文件优先的记忆与技能',
      'prin.2.body': '记忆不是黑盒数据库，而是你能直接打开、编辑和用 Git 追踪的 Markdown；技能也不用私有格式，一份标准 <code>SKILL.md</code> 就能迁移和复用。',
      'prin.3.title': '原生轻量与硬边界',
      'prin.3.body': 'Rust 与 GPUI 直绘桌面，没有内嵌浏览器外壳。模型负责推理，宿主负责权限、凭据与进程隔离——自由发挥的前提是边界不可被语言绕过。',
      'quickstart.title': '在 Windows 上从源码构建',
      'quickstart.lead': '准备 <code>Rust 1.96.0</code> 工具链与 PowerShell，依次执行右侧四行命令即可启动。首次编译 GPUI 依赖需要几分钟，之后增量构建很快。',
      'quickstart.note1': '启动后按 <code>Alt + Shift + X</code> 可随时呼出或隐藏窗口。',
      'quickstart.note2': '点击右上角<strong>设置齿轮</strong>，在「模型」页选择内置预设（DeepSeek、OpenAI、OpenRouter、阿里云百炼）或填入自定义 OpenAI 兼容端点。',
      'quickstart.note3': 'API Key 与 MCP Bearer Token 只写入 Windows Credential Manager，不落在配置文件中。',
      'quickstart.note4': '项目以 MIT License 开源，欢迎审阅源码与提交 Issue。',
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
      'meta.desc': 'Metis is a minimal native Windows desktop agent built with Rust and GPUI: four frozen core primitives, file-first memory and skills, opt-in MCP tool allowlists, and dual themes.',
      'nav.aria': 'Main navigation',
      'nav.showcase': 'Showcase',
      'nav.capabilities': 'Capabilities',
      'nav.principles': 'Principles',
      'nav.quickstart': 'Get started',
      'theme.aria': 'Toggle between Ceramic and Obsidian themes',
      'theme.ceramic': 'Ceramic',
      'theme.obsidian': 'Obsidian',
      'hero.lead': 'Only four core primitives, with knowledge and tools delegated to standard SKILL.md files and MCP. Metis is a quiet native Windows agent: built with crisp CJK typography, firm on security boundaries, and never making decisions for the model.',
      'hero.ctaPrimary': 'Build from source',
      'hero.ctaSecondary': 'Explore the UI',
      'showcase.title': 'Interface, as it is',
      'showcase.sub': 'Click the window to inspect it up close, or toggle the theme above to compare Ceramic and Obsidian live.',
      'stage.railLabel': 'Interface scenes',
      'stage.frameAria': 'Enlarge current scene screenshot',
      'stage.zoomHint': 'Click window to enlarge',
      'stage.compareHint': 'Toggle theme at top right',
      'capabilities.title': 'Crafted for daily flow',
      'cap.1.title': 'Per-session workspaces and <code>@</code> references',
      'cap.1.body': 'Each session binds its own working directory. Type <code>@</code> to search project files instantly, or drop in external text and clipboard images (<code>#图片1</code>).',
      'cap.2.title': 'Inline revision and streaming queue',
      'cap.2.body': 'Keep typing during a run to queue the next message, or press <code>Ctrl + Enter</code> to steer mid-stream. Edit any past prompt in place and regenerate.',
      'cap.3.title': 'Layered memory with one-click undo',
      'cap.3.body': '<code>SOUL.md</code>, <code>MEMORY.md</code>, and topical <code>memory/</code> notes all live as plain Markdown, backed by host-level redaction, delete guards, and line-level undo history.',
      'cap.4.title': 'Progressive skill disclosure',
      'cap.4.body': 'Native compatibility with <code>~/.agents/skills</code> and <code>~/.metis/skills</code> loads only what a task needs; search and toggle individual skills instantly in Settings.',
      'cap.5.title': 'Multi-server MCP allowlists',
      'cap.5.body': 'Connect multiple Streamable HTTP servers: discover tools first, then grant them selectively. Bearer tokens live only in Windows Credential Manager.',
      'cap.6.title': 'Dual themes and CJK typography',
      'cap.6.body': 'Follow the system between Ceramic and Obsidian automatically, with CJK kinsoku line breaking, precise text selection, and a non-intrusive global hotkey.',
      'principles.title': 'Reasoning to the model, boundaries to the host',
      'principles.sub': 'Capabilities grow while the kernel stays restrained. Less orchestration magic, more predictable behavior.',
      'prin.1.title': 'A four-primitive core',
      'prin.1.body': '<code>read_file</code>, <code>write_file</code>, <code>edit_file</code>, and <code>shell</code> cover real work without piling up narrow task-specific tools. A smaller tool surface makes model choices clearer and audits simpler.',
      'prin.2.title': 'File-first memory and skills',
      'prin.2.body': 'Memory is not an opaque database, but Markdown you can open, edit, and track with Git. Skills need no private format either — one standard <code>SKILL.md</code> travels anywhere.',
      'prin.3.title': 'Native lightness, hard boundaries',
      'prin.3.body': 'Rust and GPUI render directly to the desktop with no embedded browser shell. Models reason; the host enforces permissions, credentials, and process isolation — boundaries language cannot talk past.',
      'quickstart.title': 'Build from source on Windows',
      'quickstart.lead': 'With the <code>Rust 1.96.0</code> toolchain and PowerShell ready, run the four commands to launch. The first GPUI build takes a few minutes; incremental builds are fast afterwards.',
      'quickstart.note1': 'Once running, press <code>Alt + Shift + X</code> to summon or hide the window from anywhere.',
      'quickstart.note2': 'Click the <strong>Settings gear</strong> at the top right to pick a preset (DeepSeek, OpenAI, OpenRouter, Alibaba Bailian) or enter any custom OpenAI-compatible endpoint.',
      'quickstart.note3': 'API keys and MCP Bearer tokens are written only to Windows Credential Manager, never to config files.',
      'quickstart.note4': 'Open source under the MIT License — read the code and file issues freely.',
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
