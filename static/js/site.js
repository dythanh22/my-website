(() => {
  // 1. Web Audio lightswitch sound (on: [0, 0.3], off: [0.5, 0.3], gain: 0.05)
  let audioCtx = null;
  let switchBuffer = null;

  async function playThemeSound(isDarkNow) {
    try {
      const AudioContextCtor = window.AudioContext || window.webkitAudioContext;
      if (!AudioContextCtor) return;
      if (!audioCtx) audioCtx = new AudioContextCtor();
      if (audioCtx.state === "suspended") await audioCtx.resume();
      if (!switchBuffer) {
        const res = await fetch("/lightswitch.mp3");
        if (!res.ok) return;
        switchBuffer = await audioCtx.decodeAudioData(await res.arrayBuffer());
      }
      const src = audioCtx.createBufferSource();
      const gain = audioCtx.createGain();
      src.buffer = switchBuffer;
      gain.gain.value = 0.05;
      src.connect(gain);
      gain.connect(audioCtx.destination);
      const offset = isDarkNow ? 0.5 : 0.0;
      src.start(0, offset, 0.3);
    } catch {
      // Audio playback is best-effort
    }
  }

  // 2. Theme toggle with 1-frame transition suppression & cross-tab sync
  function applyTheme(theme) {
    const resolved =
      theme === "dark" ||
      (theme !== "light" && window.matchMedia("(prefers-color-scheme: dark)").matches)
        ? "dark"
        : "light";
    const root = document.documentElement;
    root.classList.add("theme-switching");
    root.classList.remove("light", "dark");
    root.classList.add(resolved);
    root.style.colorScheme = resolved;
    requestAnimationFrame(() => {
      requestAnimationFrame(() => root.classList.remove("theme-switching"));
    });
    return resolved;
  }

  document.querySelectorAll("[data-theme-toggle]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const isCurrentlyDark = document.documentElement.classList.contains("dark");
      const next = isCurrentlyDark ? "light" : "dark";
      try {
        localStorage.setItem("theme", next);
      } catch {
        // ignore storage errors
      }
      applyTheme(next);
      playThemeSound(next === "dark");
    });
  });

  window.addEventListener("storage", (e) => {
    if (e.key === "theme" && e.newValue) {
      applyTheme(e.newValue);
    }
  });

  // 3. Desktop Lists menu (400ms close delay, click/key pin, 700ms touch lock)
  const listsMenu = document.querySelector("[data-lists-menu]");
  if (listsMenu) {
    const trigger = listsMenu.querySelector("[data-lists-trigger]");
    let pinned = false;
    let closeTimer = null;
    let touchLockUntil = 0;

    function setOpen(open) {
      listsMenu.setAttribute("data-open", open ? "true" : "false");
      if (trigger) trigger.setAttribute("aria-expanded", open ? "true" : "false");
    }

    listsMenu.addEventListener("pointerenter", (e) => {
      if (e.pointerType === "touch") return;
      if (closeTimer) clearTimeout(closeTimer);
      setOpen(true);
    });

    listsMenu.addEventListener("pointerleave", (e) => {
      if (e.pointerType === "touch" || pinned) return;
      closeTimer = setTimeout(() => setOpen(false), 400);
    });

    if (trigger) {
      trigger.addEventListener("pointerdown", (e) => {
        if (e.pointerType === "touch") touchLockUntil = Date.now() + 700;
      });
      trigger.addEventListener("click", () => {
        if (pinned && Date.now() < touchLockUntil) return;
        if (pinned) {
          pinned = false;
          setOpen(false);
        } else {
          pinned = true;
          setOpen(true);
        }
      });
    }

    document.addEventListener("click", (e) => {
      if (!listsMenu.contains(e.target)) {
        pinned = false;
        setOpen(false);
      }
    });

    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && listsMenu.getAttribute("data-open") === "true") {
        pinned = false;
        setOpen(false);
        if (trigger) trigger.focus();
      }
    });

    window.addEventListener("resize", () => {
      if (window.innerWidth < 768) {
        pinned = false;
        setOpen(false);
      }
    });
  }

  // 4. Mobile drawer with focus trap (works without JS via :target)
  const drawer = document.querySelector("[data-mobile-drawer]");
  const backdrop = document.querySelector("[data-drawer-backdrop]");
  const openBtn = document.querySelector("[data-drawer-open]");
  const closeBtn = document.querySelector("[data-drawer-close]");

  if (drawer && backdrop && openBtn) {
    function getDrawerFocusable() {
      return Array.from(
        drawer.querySelectorAll('a[href], button:not([disabled]), [tabindex]:not([tabindex="-1"])'),
      );
    }

    function setDrawer(open) {
      drawer.setAttribute("data-open", open ? "true" : "false");
      backdrop.setAttribute("data-open", open ? "true" : "false");
      openBtn.setAttribute("aria-expanded", open ? "true" : "false");
      if (!open && window.location.hash === "#mobile-drawer") {
        history.replaceState(null, "", window.location.pathname + window.location.search);
      }
      if (open && closeBtn) closeBtn.focus();
      if (!open) openBtn.focus();
    }

    openBtn.addEventListener("click", (e) => {
      e.preventDefault();
      setDrawer(true);
    });
    if (closeBtn) {
      closeBtn.addEventListener("click", (e) => {
        e.preventDefault();
        setDrawer(false);
      });
    }
    backdrop.addEventListener("click", () => setDrawer(false));
    drawer.querySelectorAll(".drawer-link").forEach((a) =>
      a.addEventListener("click", () => {
        drawer.setAttribute("data-open", "false");
        backdrop.setAttribute("data-open", "false");
      }),
    );

    drawer.addEventListener("keydown", (e) => {
      if (e.key !== "Tab" || drawer.getAttribute("data-open") !== "true") return;
      const focusable = getDrawerFocusable();
      if (focusable.length === 0) return;
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    });

    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && drawer.getAttribute("data-open") === "true") {
        setDrawer(false);
      }
    });
    const desktopMq = window.matchMedia("(min-width: 768px)");
    const closeIfDesktop = () => {
      if (window.innerWidth >= 768 && drawer.getAttribute("data-open") === "true") {
        setDrawer(false);
      }
    };
    window.addEventListener("resize", closeIfDesktop);
    desktopMq.addEventListener("change", closeIfDesktop);
  }

  // 5. Reading progress bar
  const progressFill = document.querySelector("[data-reading-progress]");
  const articleEl = document.querySelector("[data-reading-target]");
  if (progressFill && articleEl) {
    function updateProgress() {
      const rect = articleEl.getBoundingClientRect();
      const total = Math.max(1, articleEl.offsetHeight - window.innerHeight);
      const scrolled = Math.min(total, Math.max(0, -rect.top));
      progressFill.style.width = `${(scrolled / total) * 100}%`;
    }
    window.addEventListener("scroll", updateProgress, { passive: true });
    window.addEventListener("resize", updateProgress, { passive: true });
    updateProgress();
  }

  // 6. Copy link & copy code buttons
  document.querySelectorAll("[data-copy-url]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const url = btn.getAttribute("data-copy-url") || window.location.href;
      try {
        await navigator.clipboard.writeText(url);
        const orig = btn.textContent;
        btn.textContent = "Copied";
        setTimeout(() => {
          btn.textContent = orig;
        }, 2000);
      } catch {
        // ignore clipboard error
      }
    });
  });

  document.querySelectorAll("[data-copy-code]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const block = btn.closest(".codeblock");
      const code = block?.querySelector("code")?.textContent || "";
      try {
        await navigator.clipboard.writeText(code);
        btn.textContent = "Copied";
        setTimeout(() => {
          btn.textContent = "Copy";
        }, 2000);
      } catch {
        // ignore clipboard error
      }
    });
  });

  // 7. Books instant tab switching + cover fallback chain (/api/book-cover -> durable -> icon)
  const booksRoot = document.querySelector("[data-books-root]");
  if (booksRoot) {
    const tabs = booksRoot.querySelectorAll("[data-book-tab]");
    const panels = booksRoot.querySelectorAll("[data-book-panel]");
    tabs.forEach((tab) => {
      tab.addEventListener("click", (e) => {
        e.preventDefault();
        const target = tab.getAttribute("data-book-tab");
        tabs.forEach((t) =>
          t.setAttribute("aria-selected", t.getAttribute("data-book-tab") === target ? "true" : "false"),
        );
        panels.forEach((p) => {
          p.hidden = p.getAttribute("data-book-panel") !== target;
        });
        booksRoot.setAttribute("data-active-filter", target || "all");
      });
    });

    booksRoot.querySelectorAll(".book-cover-img").forEach((img) => {
      const handleErr = () => {
        const durable = img.getAttribute("data-durable-src") || "";
        if (durable && img.getAttribute("data-tried-durable") !== "1") {
          img.setAttribute("data-tried-durable", "1");
          img.src = durable;
          return;
        }
        img.hidden = true;
        const fallback = img.parentElement?.querySelector(".book-cover-fallback");
        if (fallback) fallback.hidden = false;
      };
      img.addEventListener("error", handleErr);
      if (img.complete && img.naturalWidth === 0) handleErr();
    });
  }

  // 8. Tools instant platform tab switching
  const toolsRoot = document.querySelector("[data-tools-root]");
  if (toolsRoot) {
    const tabs = toolsRoot.querySelectorAll("[data-tool-tab]");
    const panels = toolsRoot.querySelectorAll("[data-tool-panel]");
    tabs.forEach((tab) => {
      tab.addEventListener("click", (e) => {
        e.preventDefault();
        const target = tab.getAttribute("data-tool-tab");
        tabs.forEach((t) =>
          t.setAttribute("aria-selected", t.getAttribute("data-tool-tab") === target ? "true" : "false"),
        );
        panels.forEach((p) => {
          p.hidden = p.getAttribute("data-tool-panel") !== target;
        });
        toolsRoot.setAttribute("data-active-tab", target || "Mac");
      });
    });
  }

  // 9. Photos lightbox (z-index: 200, scroll lock, ArrowLeft/Right, Escape, focus trap, return focus)
  const lightbox = document.querySelector("[data-photo-lightbox]");
  if (lightbox) {
    const imgEl = lightbox.querySelector("[data-lightbox-img]");
    const captionEl = lightbox.querySelector("[data-lightbox-caption]");
    const closeBtn = lightbox.querySelector("[data-lightbox-close]");
    const prevBtn = lightbox.querySelector("[data-lightbox-prev]");
    const nextBtn = lightbox.querySelector("[data-lightbox-next]");

    let activePhotos = [];
    let activeIdx = 0;
    let openerEl = null;
    let prevOverflow = "";

    function renderActive() {
      const item = activePhotos[activeIdx];
      if (!item) return;
      imgEl.src = item.url;
      imgEl.alt = item.alt || "";
      captionEl.textContent = item.caption || "";
      captionEl.hidden = !item.caption;
      const multi = activePhotos.length >= 2;
      prevBtn.hidden = !multi;
      nextBtn.hidden = !multi;
    }

    function openLightbox(tripName, photos, idx, opener) {
      activePhotos = photos;
      activeIdx = idx;
      openerEl = opener;
      lightbox.setAttribute("aria-label", `${tripName} photos`);
      renderActive();
      prevOverflow = document.body.style.overflow;
      document.body.style.overflow = "hidden";
      lightbox.hidden = false;
      lightbox.setAttribute("data-open", "true");
      closeBtn.focus();
    }

    function closeLightbox() {
      if (lightbox.hidden) return;
      lightbox.hidden = true;
      lightbox.setAttribute("data-open", "false");
      document.body.style.overflow = prevOverflow;
      if (openerEl && typeof openerEl.focus === "function") {
        openerEl.focus();
      }
      openerEl = null;
    }

    document.querySelectorAll("[data-photo-trip]").forEach((tripEl) => {
      const tripName = tripEl.getAttribute("data-trip-name") || "Trip";
      let photos = [];
      try {
        photos = JSON.parse(tripEl.getAttribute("data-trip-photos") || "[]");
      } catch {
        photos = [];
      }
      tripEl.querySelectorAll("[data-photo-open]").forEach((btn) => {
        btn.addEventListener("click", () => {
          const idx = Number(btn.getAttribute("data-photo-open") || "0");
          openLightbox(tripName, photos, idx, btn);
        });
      });
    });

    closeBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      closeLightbox();
    });
    prevBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      if (activePhotos.length < 2) return;
      activeIdx = (activeIdx - 1 + activePhotos.length) % activePhotos.length;
      renderActive();
    });
    nextBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      if (activePhotos.length < 2) return;
      activeIdx = (activeIdx + 1) % activePhotos.length;
      renderActive();
    });
    imgEl.addEventListener("click", (e) => e.stopPropagation());
    captionEl.addEventListener("click", (e) => e.stopPropagation());
    lightbox.addEventListener("click", () => closeLightbox());

    document.addEventListener("keydown", (e) => {
      if (lightbox.hidden) return;
      if (e.key === "Escape") {
        e.preventDefault();
        closeLightbox();
        return;
      }
      if (e.key === "Tab") {
        const focusable = [closeBtn, prevBtn, nextBtn].filter((el) => !el.hidden);
        if (focusable.length === 0) return;
        const first = focusable[0];
        const last = focusable[focusable.length - 1];
        if (e.shiftKey && document.activeElement === first) {
          e.preventDefault();
          last.focus();
        } else if (!e.shiftKey && document.activeElement === last) {
          e.preventDefault();
          first.focus();
        }
        return;
      }
      if (activePhotos.length < 2) return;
      if (e.key === "ArrowRight") {
        e.preventDefault();
        activeIdx = (activeIdx + 1) % activePhotos.length;
        renderActive();
      } else if (e.key === "ArrowLeft") {
        e.preventDefault();
        activeIdx = (activeIdx - 1 + activePhotos.length) % activePhotos.length;
        renderActive();
      }
    });
  }

  // 10. Subscribe forms (JSON POST to /api/addSubscriber with accessible status/alert feedback)
  const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
  const CONN_ERR = "Couldn't subscribe. Check your connection and try again.";

  document.querySelectorAll("[data-subscribe-root]").forEach((root) => {
    const form = root.querySelector("[data-subscribe-form]");
    const btn = root.querySelector("[data-subscribe-btn]");
    const okEl = root.querySelector("[data-subscribe-success]");
    const errEl = root.querySelector("[data-subscribe-error]");
    const emailInput = form?.querySelector('input[name="email"]');
    const hpInput = form?.querySelector('input[name="company_website"]');
    if (!form || !btn || !emailInput) return;

    emailInput.addEventListener("input", () => {
      if (errEl) {
        errEl.hidden = true;
        errEl.textContent = "";
      }
    });

    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      if (errEl) {
        errEl.hidden = true;
        errEl.textContent = "";
      }

      const email = emailInput.value.trim();
      if (!email) {
        if (errEl) {
          errEl.textContent = "Enter your email address";
          errEl.hidden = false;
        }
        emailInput.focus();
        return;
      }
      if (!EMAIL_RE.test(email)) {
        if (errEl) {
          errEl.textContent = "Enter an email address like you@email.com";
          errEl.hidden = false;
        }
        emailInput.focus();
        return;
      }

      const origText = btn.textContent;
      btn.disabled = true;
      btn.textContent = "Subscribing…";
      btn.setAttribute("aria-busy", "true");

      try {
        const res = await fetch("/api/addSubscriber", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            email,
            referrer_url: window.location.href,
            company_website: hpInput ? hpInput.value : "",
          }),
        });
        let data = null;
        try {
          data = await res.json();
        } catch {
          data = null;
        }
        if (!res.ok || (data && data.error)) {
          if (errEl) {
            errEl.textContent = (data && data.error) || CONN_ERR;
            errEl.hidden = false;
          }
        } else {
          form.hidden = true;
          if (okEl) {
            okEl.hidden = false;
            okEl.focus();
          }
        }
      } catch {
        if (errEl) {
          errEl.textContent = CONN_ERR;
          errEl.hidden = false;
        }
      } finally {
        btn.disabled = false;
        btn.textContent = origText;
        btn.setAttribute("aria-busy", "false");
      }
    });
  });

  // 11. Newsletter preview reveal (also works without JS via :target)
  const previewRoot = document.querySelector("[data-newsletter-preview-root]");
  if (previewRoot) {
    const openBtn = previewRoot.querySelector("[data-newsletter-preview-open]");
    const box = previewRoot.querySelector("[data-newsletter-preview-box]");
    if (openBtn && box) {
      openBtn.addEventListener("click", (e) => {
        e.preventDefault();
        box.setAttribute("data-open", "true");
        openBtn.hidden = true;
      });
    }
  }

  // Admin dashboard: instant content filter tabs & search
  const adminContentRoot = document.querySelector("[data-admin-content-root]");
  if (adminContentRoot) {
    const tabs = Array.from(adminContentRoot.querySelectorAll("[data-content-filter]"));
    const searchInput = adminContentRoot.querySelector("[data-content-search]");
    const cards = Array.from(adminContentRoot.querySelectorAll(".admin-entry-card"));
    const emptyMsg = adminContentRoot.querySelector("[data-content-empty]");
    let activeFilter = "all";

    const applyFilter = () => {
      const q = (searchInput ? searchInput.value : "").trim().toLowerCase();
      let visible = 0;
      cards.forEach((card) => {
        const kind = card.getAttribute("data-kind") || "";
        const status = card.getAttribute("data-status") || "";
        const hay = card.getAttribute("data-search") || "";
        const matchTab =
          activeFilter === "all" ||
          (activeFilter === "draft" && status === "draft") ||
          (activeFilter === "post" && kind === "post") ||
          (activeFilter === "page" && kind === "page");
        const matchSearch = !q || hay.includes(q);
        const show = matchTab && matchSearch;
        card.hidden = !show;
        if (show) visible += 1;
      });
      if (emptyMsg) emptyMsg.hidden = visible > 0;
    };

    tabs.forEach((btn) => {
      btn.addEventListener("click", () => {
        activeFilter = btn.getAttribute("data-content-filter") || "all";
        tabs.forEach((b) => b.setAttribute("aria-selected", String(b === btn)));
        applyFilter();
      });
    });
    if (searchInput) {
      searchInput.addEventListener("input", applyFilter);
    }
  }

  // Admin post/page form: live Vietnamese slug preview, description counter, auto-resize body
  const adminPostForm = document.querySelector("[data-admin-post-form]");
  if (adminPostForm) {
    const isNew = adminPostForm.getAttribute("data-is-new") === "1";
    const prefix = adminPostForm.getAttribute("data-slug-prefix") || "/blog/";
    const titleInput = adminPostForm.querySelector("[data-title-input]");
    const slugInput = adminPostForm.querySelector("[data-slug-input]");
    const slugHint = adminPostForm.querySelector("[data-slug-hint]");
    const descInput = adminPostForm.querySelector("[data-desc-input]");
    const descCounter = adminPostForm.querySelector("[data-desc-counter]");

    const slugifyVi = (raw) =>
      raw
        .trim()
        .replace(/[đĐ]/g, "d")
        .normalize("NFD")
        .replace(/[\u0300-\u036f]/g, "")
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, "-")
        .replace(/^-+|-+$/g, "");

    const updateSlugHint = () => {
      if (!slugHint || !titleInput || !slugInput) return;
      const custom = slugInput.value.trim();
      const effective = custom ? slugifyVi(custom) : isNew ? slugifyVi(titleInput.value) : "";
      slugHint.textContent = effective ? `URL: ${prefix}${effective}` : "";
    };

    if (titleInput && slugInput) {
      titleInput.addEventListener("input", updateSlugHint);
      slugInput.addEventListener("input", updateSlugHint);
      updateSlugHint();
    }

    if (descInput && descCounter) {
      const updateCount = () => {
        const len = descInput.value.trim().length;
        descCounter.textContent = `${len} / 160`;
        descCounter.classList.toggle("is-over", len > 160);
      };
      descInput.addEventListener("input", updateCount);
      updateCount();
    }

    adminPostForm.querySelectorAll("textarea[data-autoresize]").forEach((ta) => {
      const resize = () => {
        ta.style.height = "auto";
        ta.style.height = `${Math.max(ta.scrollHeight, 220)}px`;
      };
      ta.addEventListener("input", resize);
      resize();
    });
  }

  // Public /books: book suggestion form -> POST /api/sendSuggestion
  const suggestForm = document.querySelector("[data-book-suggestion-form]");
  if (suggestForm) {
    const statusEl = suggestForm.querySelector("[data-book-suggestion-status]");
    const submitBtn = suggestForm.querySelector("button[type='submit']");
    suggestForm.addEventListener("submit", async (e) => {
      e.preventDefault();
      const fd = new FormData(suggestForm);
      const payload = {
        title: String(fd.get("title") || "").trim(),
        author: String(fd.get("author") || "").trim(),
        message: String(fd.get("message") || "").trim(),
        website: String(fd.get("website") || ""),
      };
      if (submitBtn) submitBtn.disabled = true;
      if (statusEl) {
        statusEl.textContent = "Sending…";
        statusEl.className = "book-suggest-status";
      }
      try {
        const res = await fetch("/api/sendSuggestion", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          throw new Error(data.error || "Could not send suggestion.");
        }
        suggestForm.reset();
        if (statusEl) {
          statusEl.textContent = "Thanks for the recommendation!";
          statusEl.className = "book-suggest-status is-ok";
        }
      } catch (err) {
        if (statusEl) {
          statusEl.textContent = err instanceof Error ? err.message : "Could not send suggestion.";
          statusEl.className = "book-suggest-status is-error";
        }
      } finally {
        if (submitBtn) submitBtn.disabled = false;
      }
    });
  }
})();
