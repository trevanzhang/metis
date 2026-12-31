(function () {
  var root = document.documentElement;
  var toggleBtn = document.getElementById('theme-toggle');
  var themeLabel = document.getElementById('theme-label');
  var welcomeShot = document.getElementById('welcome-shot');
  var copyBtn = document.getElementById('copy-cmd');
  var buildCmd = document.getElementById('build-cmd');
  var lightbox = document.getElementById('lightbox');
  var lightboxImg = document.getElementById('lightbox-img');
  var lightboxCaption = document.getElementById('lightbox-caption');
  var lightboxClose = document.getElementById('lightbox-close');
  var langButtons = document.querySelectorAll('.lang-btn');
  var metaDescription = document.querySelector('meta[name="description"]');
  var themeColorMeta = document.querySelector('meta[name="theme-color"]');
  var copyResetTimer = null;
  var copyState = 'idle';

  var COPY = {
    zh: {
      metaTitle: 'Metis · a freehand agent',
      metaDescription: 'Metis（墨提斯）是一款原生 Rust 与 GPUI 打造的极简桌面端 Agent。以简驭繁，随心而动。Minimal harness, practical wisdom.',
      brandAria: 'Metis 首页',
      navAria: '主导航',
      navShowcase: '界面',
      navPrinciples: '理念',
      navQuickstart: '开始使用',
      langToggleAria: '切换语言',
      themeToggleAria: '切换银白陶瓷与黑曜石主题',
      themeCeramic: '银白陶瓷',
      themeObsidian: '黑曜石',
      heroLead: '原生 Rust 与 GPUI 打造的极简桌面端 Agent。四个内置原语，文件优先的长期记忆与开放技能生态，按需挂载 MCP，随唤随用。',
      ctaPrimary: '从源码构建',
      ctaSecondary: '查看界面',
      showcaseTitle: '克制于表，灵动于里',
      showcaseSub: '默认延续对话，无多余脚手架与干扰弹窗。点击任意界面可放大细看。',
      shot1Alt: 'Metis 桌面端欢迎页，展示正圆狐狸徽章、底层暗纹与以简驭繁随心而动标语',
      shot1Zoom: '欢迎页：正圆品牌徽章、底层狐狸暗纹与无标点双语 Slogan',
      shot1Title: '静候一念',
      shot1Desc: '呼出即空白画布与「随心输入」，没有角色选择器，也没有推销式引导按钮。',
      shot2Alt: 'Metis 桌面端真实对话界面，回答自身身份、主目录与访问模式，背景透出淡狐狸暗纹',
      shot2Zoom: '对话态：独立身份边界与退入纸底的 Metis 暗纹',
      shot2Title: '它永远是它自己',
      shot2Desc: '独立主目录与清晰安全边界，开始对话后狐狸暗纹自然退入纸底，阅读零干扰。',
      principlesTitle: '把推理还给模型，把边界留给宿主',
      principlesSub: '随着模型能力持续提升，宿主越克制，Agent 越能自由施展。',
      p1Title: '四原语内核',
      p1Body: '内置工具冻结为 <code>read_file</code>、<code>write_file</code>、<code>edit_file</code>、<code>shell</code>。不堆砌硬编码路由与窄口径小工具，把拆解与权变交给模型本身。',
      p2Title: '文件优先的记忆与技能',
      p2Body: '<code>SOUL.md</code>、<code>MEMORY.md</code> 与标准 <code>SKILL.md</code> 全部以人类可直接阅读编辑的纯 Markdown 存放在 <code>~/.metis/</code>，自动兼容公共目录 <code>~/.agents/skills</code>，并由宿主提供脱敏、防误删与撤销历史。',
      p3Title: '原生轻量与硬边界',
      p3Body: '基于 Rust、GPUI 与 yoagent 构建单一原生可执行文件，无 Electron 或脚本运行时。支持「限制访问 / 完全访问」一键切换，凭据仅存系统凭据库，配置与数据库始终受硬保护。',
      quickstartTitle: '在 Windows 上从源码构建',
      quickstartBody: '需要 Rust <code>1.96.0</code>。构建完成后启动 <code>metis.exe</code>，按下默认全局热键 <code>Alt + Shift + X</code> 即可随时呼出，在右上角设置中填入 OpenAI Compatible 模型配置即可使用。',
      quickstartMeta: '数据目录 <code>~/.metis/</code> · 公共技能 <code>~/.agents/skills/</code> · MIT 开源协议',
      copyCommand: '复制命令',
      copyCopied: '已复制',
      footerNavAria: '页脚链接',
      footerCredits: '基于 GPUI、yoagent、Agent Skills 与 MCP 构建',
      lightboxAria: '界面放大预览',
      lightboxClose: '关闭',
      lightboxCloseAria: '关闭预览'
    },
    en: {
      metaTitle: 'Metis · a freehand agent',
      metaDescription: 'Metis is a minimal native desktop agent built with Rust and GPUI. Minimal harness, practical wisdom.',
      brandAria: 'Metis home',
      navAria: 'Main navigation',
      navShowcase: 'Showcase',
      navPrinciples: 'Principles',
      navQuickstart: 'Quick Start',
      langToggleAria: 'Switch language',
      themeToggleAria: 'Toggle Ceramic and Obsidian themes',
      themeCeramic: 'Ceramic',
      themeObsidian: 'Obsidian',
      heroLead: 'A minimal native desktop agent built with Rust and GPUI. Four built-in primitives, file-first long-term memory, and an open skill ecosystem, with MCP mounted on demand and ready when summoned.',
      ctaPrimary: 'Build from Source',
      ctaSecondary: 'View Showcase',
      showcaseTitle: 'Restrained on the surface, alive within',
      showcaseSub: 'Conversations carry on by default, with no extra scaffolding or interruptive popups. Click any screenshot to enlarge.',
      shot1Alt: 'Metis desktop welcome screen with a circular fox medallion, subtle background watermark, and the Minimal harness, practical wisdom motto',
      shot1Zoom: 'Welcome screen: circular brand medallion, subtle fox watermark, and a punctuation-free bilingual slogan',
      shot1Title: 'Waiting for a thought',
      shot1Desc: 'Summon it to a blank canvas and a freehand composer, with no persona picker and no pushy onboarding buttons.',
      shot2Alt: 'Metis desktop conversation view showing its identity, home directory, and access mode with a faint fox watermark in the background',
      shot2Zoom: 'Conversation view: clear identity boundaries and the Metis watermark receding into the paper',
      shot2Title: 'Always itself',
      shot2Desc: 'Its own home directory and clear security boundaries; once a conversation starts, the fox watermark fades into the paper for distraction-free reading.',
      principlesTitle: 'Leave reasoning to the model, boundaries to the host',
      principlesSub: 'As models grow more capable, a more restrained host gives the agent more room to work.',
      p1Title: 'Four-primitive core',
      p1Body: 'Built-in tools are frozen to <code>read_file</code>, <code>write_file</code>, <code>edit_file</code>, and <code>shell</code>. No pile of hardcoded routes or narrow-purpose tools; decomposition and judgment stay with the model.',
      p2Title: 'File-first memory and skills',
      p2Body: '<code>SOUL.md</code>, <code>MEMORY.md</code>, and standard <code>SKILL.md</code> files live as plain Markdown under <code>~/.metis/</code> that humans and agents can read and edit directly, automatically compatible with the shared <code>~/.agents/skills</code> directory, with host-side redaction, delete protection, and undo history.',
      p3Title: 'Native and light, with hard boundaries',
      p3Body: 'A single native binary built with Rust, GPUI, and yoagent, with no Electron or script runtime. Switch between Restricted and Full Access with one click, while credentials stay in the OS credential manager and configuration and databases remain under hard protection.',
      quickstartTitle: 'Build from source on Windows',
      quickstartBody: 'Requires Rust <code>1.96.0</code>. Once built, launch <code>metis.exe</code> and press the default global hotkey <code>Alt + Shift + X</code> to summon it anywhere, then add an OpenAI Compatible model in Settings (top right) to get started.',
      quickstartMeta: 'Data directory <code>~/.metis/</code> · Shared skills <code>~/.agents/skills/</code> · MIT License',
      copyCommand: 'Copy command',
      copyCopied: 'Copied',
      footerNavAria: 'Footer links',
      footerCredits: 'Built with GPUI, yoagent, Agent Skills & MCP',
      lightboxAria: 'Enlarged screenshot preview',
      lightboxClose: 'Close',
      lightboxCloseAria: 'Close preview'
    }
  };

  function currentLocale() {
    return root.getAttribute('data-locale') === 'en' ? 'en' : 'zh';
  }

  function t(key) {
    var dict = COPY[currentLocale()] || COPY.zh;
    return Object.prototype.hasOwnProperty.call(dict, key) ? dict[key] : (COPY.zh[key] || '');
  }

  function refreshThemeLabel() {
    if (!themeLabel) return;
    var theme = root.getAttribute('data-theme') === 'obsidian' ? 'obsidian' : 'ceramic';
    themeLabel.textContent = theme === 'obsidian' ? t('themeObsidian') : t('themeCeramic');
  }

  function refreshCopyButton() {
    if (!copyBtn) return;
    copyBtn.textContent = copyState === 'copied' ? t('copyCopied') : t('copyCommand');
  }

  function applyTheme(theme, persist) {
    var next = theme === 'obsidian' ? 'obsidian' : 'ceramic';
    root.setAttribute('data-theme', next);
    if (themeColorMeta) {
      themeColorMeta.setAttribute('content', next === 'obsidian' ? '#0D0F12' : '#F3F4F6');
    }
    refreshThemeLabel();
    if (welcomeShot) {
      var targetSrc = next === 'obsidian'
        ? welcomeShot.getAttribute('data-obsidian')
        : welcomeShot.getAttribute('data-ceramic');
      if (targetSrc) {
        welcomeShot.setAttribute('src', targetSrc);
      }
    }
    if (persist) {
      try {
        localStorage.setItem('metis-site-theme', next);
      } catch (_) {}
    }
  }

  function applyLocale(lang, persist) {
    var next = lang === 'en' ? 'en' : 'zh';
    root.setAttribute('lang', next === 'zh' ? 'zh-CN' : 'en');
    root.setAttribute('data-locale', next);

    if (metaDescription) {
      metaDescription.setAttribute('content', t('metaDescription'));
    }
    document.title = t('metaTitle');

    document.querySelectorAll('[data-i18n]').forEach(function (el) {
      var key = el.getAttribute('data-i18n');
      if (key) el.textContent = t(key);
    });

    document.querySelectorAll('[data-i18n-html]').forEach(function (el) {
      var key = el.getAttribute('data-i18n-html');
      if (key) el.innerHTML = t(key);
    });

    document.querySelectorAll('[data-i18n-aria]').forEach(function (el) {
      var key = el.getAttribute('data-i18n-aria');
      if (key) el.setAttribute('aria-label', t(key));
    });

    document.querySelectorAll('[data-i18n-alt]').forEach(function (el) {
      var key = el.getAttribute('data-i18n-alt');
      if (key) el.setAttribute('alt', t(key));
    });

    document.querySelectorAll('.shot-frame').forEach(function (frame) {
      var key = frame.getAttribute('data-i18n-zoom');
      if (key) frame.setAttribute('data-zoom-caption', t(key));
    });

    langButtons.forEach(function (btn) {
      var active = btn.getAttribute('data-lang') === next;
      btn.classList.toggle('is-active', active);
      btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    });

    refreshThemeLabel();
    refreshCopyButton();

    if (persist) {
      try {
        localStorage.setItem('metis-site-lang', next);
      } catch (_) {}
    }
  }

  applyTheme(root.getAttribute('data-theme') || 'ceramic', false);
  applyLocale(root.getAttribute('data-locale') || 'zh', false);

  if (toggleBtn) {
    toggleBtn.addEventListener('click', function () {
      var current = root.getAttribute('data-theme');
      applyTheme(current === 'obsidian' ? 'ceramic' : 'obsidian', true);
    });
  }

  langButtons.forEach(function (btn) {
    btn.addEventListener('click', function () {
      applyLocale(btn.getAttribute('data-lang'), true);
    });
  });

  if (copyBtn && buildCmd) {
    copyBtn.addEventListener('click', function () {
      var text = buildCmd.textContent || '';
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(function () {
          copyState = 'copied';
          refreshCopyButton();
          if (copyResetTimer) clearTimeout(copyResetTimer);
          copyResetTimer = setTimeout(function () {
            copyState = 'idle';
            refreshCopyButton();
          }, 1500);
        }).catch(function () {});
      }
    });
  }

  if (lightbox && lightboxImg && lightboxCaption) {
    var frames = document.querySelectorAll('.shot-frame');
    frames.forEach(function (frame) {
      frame.addEventListener('click', function () {
        var img = frame.querySelector('img');
        if (!img) return;
        lightboxImg.src = img.currentSrc || img.src;
        lightboxImg.alt = img.alt;
        lightboxCaption.textContent = frame.getAttribute('data-zoom-caption') || '';
        lightbox.showModal();
      });
    });

    if (lightboxClose) {
      lightboxClose.addEventListener('click', function () {
        lightbox.close();
      });
    }

    lightbox.addEventListener('click', function (event) {
      if (event.target === lightbox) {
        lightbox.close();
      }
    });
  }
})();
