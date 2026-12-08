(() => {
  const root = document.documentElement;
  const themeBtn = document.getElementById("ts-theme-toggle");

  function safeStorageGet(key) {
    try { return window.localStorage.getItem(key); } catch (_) { return null; }
  }
  function safeStorageSet(key, value) {
    try { window.localStorage.setItem(key, value); } catch (_) {}
  }

  const savedTheme = safeStorageGet("traceshow-theme");
  if (savedTheme === "light" || savedTheme === "dark") {
    root.setAttribute("data-theme", savedTheme);
  }
  function syncThemeLabel() {
    if (!themeBtn) return;
    const current = root.getAttribute("data-theme") || "auto";
    themeBtn.textContent = "Theme: " + current;
  }
  syncThemeLabel();

  if (themeBtn) {
    themeBtn.addEventListener("click", () => {
      const current = root.getAttribute("data-theme") || "auto";
      const next = current === "auto" ? "dark" : current === "dark" ? "light" : "auto";
      if (next === "auto") {
        root.removeAttribute("data-theme");
        safeStorageSet("traceshow-theme", "");
      } else {
        root.setAttribute("data-theme", next);
        safeStorageSet("traceshow-theme", next);
      }
      syncThemeLabel();
    });
  }

  const expandBtn = document.getElementById("ts-expand-all");
  const collapseBtn = document.getElementById("ts-collapse-all");
  if (expandBtn) {
    expandBtn.addEventListener("click", () => {
      document.querySelectorAll("details.ts-fold, details.ts-card").forEach((el) => {
        el.open = true;
      });
    });
  }
  if (collapseBtn) {
    collapseBtn.addEventListener("click", () => {
      document.querySelectorAll("details.ts-fold, details.ts-card").forEach((el) => {
        el.open = false;
      });
    });
  }

  function revealTarget(id) {
    const target = document.getElementById(id);
    if (!target) return;
    let cursor = target;
    while (cursor) {
      if (cursor.tagName === "DETAILS") cursor.open = true;
      cursor = cursor.parentElement;
    }
    target.scrollIntoView({ behavior: "smooth", block: "center" });
    target.classList.remove("ts-pulse");
    void target.offsetWidth;
    target.classList.add("ts-pulse");
    window.setTimeout(() => target.classList.remove("ts-pulse"), 1600);
  }

  document.addEventListener("click", (event) => {
    const refLink = event.target.closest("a.ts-ref[data-target]");
    if (refLink) {
      event.preventDefault();
      revealTarget(refLink.getAttribute("data-target"));
      return;
    }

    const copyBtn = event.target.closest("button[data-copy-target]");
    if (copyBtn) {
      const src = document.getElementById(copyBtn.getAttribute("data-copy-target"));
      if (!src) return;
      const text = src.getAttribute("data-raw-text") || src.innerText;
      const orig = copyBtn.textContent;
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(() => {
          copyBtn.textContent = "Copied";
          window.setTimeout(() => { copyBtn.textContent = orig; }, 1200);
        }).catch(() => {});
      }
      return;
    }

    const wrapBtn = event.target.closest("button[data-wrap-target]");
    if (wrapBtn) {
      const box = document.getElementById(wrapBtn.getAttribute("data-wrap-target"));
      if (!box) return;
      const wrapped = box.classList.toggle("ts-wrap");
      wrapBtn.textContent = wrapped ? "No wrap" : "Wrap";
    }
  });

  // Auto-open all details for print/PDF export, then restore state.
  let closedBeforePrint = [];
  window.addEventListener("beforeprint", () => {
    closedBeforePrint = [];
    document.querySelectorAll("details.ts-fold, details.ts-card").forEach((el) => {
      if (!el.open) {
        closedBeforePrint.push(el);
        el.open = true;
      }
    });
  });
  window.addEventListener("afterprint", () => {
    closedBeforePrint.forEach((el) => { el.open = false; });
    closedBeforePrint = [];
  });
})();
