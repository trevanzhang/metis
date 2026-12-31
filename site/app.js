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

  function applyTheme(theme, persist) {
    var next = theme === 'obsidian' ? 'obsidian' : 'ceramic';
    root.setAttribute('data-theme', next);
    if (themeLabel) {
      themeLabel.textContent = next === 'obsidian' ? '黑曜石' : '银白陶瓷';
    }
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

  applyTheme(root.getAttribute('data-theme') || 'ceramic', false);

  if (toggleBtn) {
    toggleBtn.addEventListener('click', function () {
      var current = root.getAttribute('data-theme');
      applyTheme(current === 'obsidian' ? 'ceramic' : 'obsidian', true);
    });
  }

  if (copyBtn && buildCmd) {
    copyBtn.addEventListener('click', function () {
      var text = buildCmd.textContent || '';
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(function () {
          copyBtn.textContent = '已复制';
          setTimeout(function () {
            copyBtn.textContent = '复制命令';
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
