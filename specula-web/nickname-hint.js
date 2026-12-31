// The (i) beside a nickname input and the tip it shows with the naming
// rule. The browser's own bubble only says the name is wrong, not why, so
// a refused name opens the tip instead and keeps it open until the name
// passes.
//
//   <span class="nickname-hint">
//     <label>... <input></label>
//     <button class="hint-icon" type="button">i</button>
//     <span class="hint-tip" role="tooltip" hidden>rule</span>
//   </span>
//
// `speculaNicknameHint(input)` opens it from a script, for a name the
// server refused.

// The same limits as the server's nickname and password validation.
const MIN_NICKNAME = 3;
const MAX_NICKNAME = 20;
const MAX_PASSWORD = 128;

(() => {
  const RULE = "3 to 20 letters, digits, dots, hyphens or underscores, with at least one letter.";
  const hints = new Map();

  const setUp = (wrapper) => {
    const input = wrapper.querySelector("input");
    if (!input) return;
    input.minLength = MIN_NICKNAME;
    input.maxLength = MAX_NICKNAME;
    input.pattern = "(?=.*[A-Za-z])[A-Za-z0-9._\\-]+";
    input.setAttribute("aria-describedby", "nickname-rule");
    const icon = document.createElement("button");
    icon.className = "hint-icon";
    icon.type = "button";
    icon.setAttribute("aria-controls", "nickname-rule");
    icon.setAttribute("aria-expanded", "false");
    icon.textContent = "i";
    const tip = document.createElement("span");
    tip.id = "nickname-rule";
    tip.className = "hint-tip";
    tip.setAttribute("role", "tooltip");
    tip.hidden = true;
    wrapper.append(icon, tip);
    const draw = () => {
      const rule = window.speculaT ? window.speculaT(RULE) : RULE;
      icon.setAttribute("aria-label", rule);
      tip.textContent = rule;
    };
    window.speculaOnLanguage ? window.speculaOnLanguage(draw) : draw();
    let pinned = false;
    let hovered = false;

    // Fixed, as the setup page's spectators box scrolls and would clip it.
    const place = () => {
      const anchor = input.getBoundingClientRect();
      tip.style.top = anchor.bottom + 6 + "px";
      const room = document.documentElement.clientWidth - tip.offsetWidth - 8;
      tip.style.left = Math.max(8, Math.min(anchor.left, room)) + "px";
    };
    const update = () => {
      const shown = pinned || hovered;
      tip.hidden = !shown;
      icon.setAttribute("aria-expanded", String(shown));
      if (shown) place();
    };
    const pin = () => {
      pinned = true;
      update();
    };

    icon.addEventListener("mouseenter", () => { hovered = true; update(); });
    icon.addEventListener("mouseleave", () => { hovered = false; update(); });
    icon.addEventListener("focus", () => { hovered = true; update(); });
    icon.addEventListener("blur", () => { hovered = false; update(); });
    // Touch has no hover, so a tap toggles it.
    icon.addEventListener("click", () => {
      pinned = !pinned;
      update();
    });
    input.addEventListener("invalid", (event) => {
      event.preventDefault();
      input.focus();
      pin();
    });
    input.addEventListener("input", () => {
      if (pinned && input.checkValidity()) {
        pinned = false;
        update();
      }
    });
    document.addEventListener("pointerdown", (event) => {
      if (pinned && !wrapper.contains(event.target)) {
        pinned = false;
        update();
      }
    });
    const follow = () => { if (!tip.hidden) place(); };
    window.addEventListener("resize", follow);
    document.addEventListener("scroll", follow, true);
    hints.set(input, pin);
  };

  window.speculaNicknameHint = (input) => hints.get(input)?.();

  const start = () => document.querySelectorAll(".nickname-hint").forEach(setUp);
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
  else start();
})();
