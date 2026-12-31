// The visitor's account (Discord or nickname/password sign-in), from
// `/me`. A signed-in
// visitor's nickname is the account's: it is put where the pages keep the
// nickname, so they join under it, and a page's nickname field is locked
// to it, since the server would replace anything typed anyway.
//
// `window.speculaAccount` is a promise of the `/me` answer, which a page
// awaits before it reads the stored nickname. An element `#account` gets
// the sign-in or the signed-in line.
(() => {
  const NICKNAME_KEY = "specula.nickname";
  const T = (text) => (window.speculaT ? window.speculaT(text) : text);

  window.speculaAccount = fetch("/me", { cache: "no-store" })
    .then((response) => (response.ok ? response.json() : { enabled: false }))
    .catch(() => ({ enabled: false }))
    .then((me) => {
      if (me.nickname) {
        try { localStorage.setItem(NICKNAME_KEY, me.nickname); } catch {}
      }
      return me;
    });

  const signin = new URLSearchParams(location.search).get("signin");
  const failed = signin === "failed";
  // A Discord user the server admin banned.
  const banned = signin === "banned";

  const show = (me) => {
    const nickname = document.getElementById("nickname");
    if (nickname && me.nickname) {
      nickname.value = me.nickname;
      nickname.readOnly = true;
      // The account line at the top already names the player; the field
      // stays in the form, which posts it.
      const field = nickname.closest(".nickname-hint");
      if (field) field.hidden = true;
    }
    const box = document.getElementById("account");
    if (!box || !me.enabled) return;
    const draw = () => {
      box.replaceChildren();
      if (me.nickname) {
        const line = document.createElement("span");
        line.textContent = T("Signed in as %(nickname)s").replace("%(nickname)s", () => me.nickname);
        const out = document.createElement("button");
        out.type = "button";
        out.textContent = T("Sign out");
        out.addEventListener("click", async () => {
          await fetch("/signout", { method: "POST" }).catch(() => null);
          // The stored name was the account's; the next anonymous one is the
          // visitor's own pick.
          try { localStorage.removeItem(NICKNAME_KEY); } catch {}
          location.reload();
        });
        const remove = document.createElement("button");
        remove.type = "button";
        remove.textContent = T("Delete account");
        remove.addEventListener("click", async () => {
          if (!confirm(T("Delete your account? Its nickname becomes free for anyone to take."))) return;
          const response = await fetch("/account/delete", { method: "POST" }).catch(() => null);
          if (!response?.ok) return;
          try { localStorage.removeItem(NICKNAME_KEY); } catch {}
          location.reload();
        });
        box.append(line, out, remove);
      } else {
        const link = document.createElement("a");
        link.href = "/auth/discord";
        link.textContent = T("Sign in with Discord");
        box.append(link);
        // A nickname/password account, which only a browser that played
        // an open challenge long enough could create.
        const open = document.createElement("button");
        open.type = "button";
        open.className = "link";
        open.textContent = T("Sign in with password");
        const form = document.createElement("form");
        form.className = "account-password";
        form.hidden = true;
        const field = (label, name, type, complete) => {
          const wrap = document.createElement("label");
          const text = document.createElement("span");
          text.textContent = T(label);
          const input = document.createElement("input");
          input.name = name;
          input.type = type;
          input.required = true;
          input.maxLength = name === "password" ? MAX_PASSWORD : MAX_NICKNAME;
          input.autocomplete = complete;
          wrap.append(text, " ", input);
          return wrap;
        };
        const submit = document.createElement("button");
        submit.type = "submit";
        submit.textContent = T("Sign in");
        const error = document.createElement("span");
        error.className = "account-failed";
        error.hidden = true;
        form.append(
          field("Nickname", "nickname", "text", "username"),
          field("Password", "password", "password", "current-password"),
          submit,
          error,
        );
        open.addEventListener("click", () => {
          form.hidden = !form.hidden;
          if (!form.hidden) form.querySelector("input").focus();
        });
        form.addEventListener("submit", async (event) => {
          event.preventDefault();
          error.hidden = true;
          const body = new URLSearchParams(new FormData(form));
          const response = await fetch("/signin/password", { method: "POST", body }).catch(() => null);
          if (response?.ok) {
            location.reload();
            return;
          }
          const reason = response ? await response.text() : "";
          error.textContent = T("Cannot sign in: %(error)s").replace("%(error)s", () => T(reason));
          error.hidden = false;
        });
        box.append(open);
        // Always offered, so the rule is found: /signup shows the form to a
        // browser that qualified and the rule to any other.
        if (me.password_signup_mins > 0) {
          const register = document.createElement("a");
          register.href = "/signup";
          register.textContent = T("Register");
          box.append(register);
        }
        box.append(form);
        if (failed || banned) {
          const note = document.createElement("span");
          note.className = "account-failed";
          note.textContent = banned ? T("You are banned from this server.") : T("Sign-in failed. Try again.");
          box.append(note);
        }
      }
      box.hidden = false;
    };
    window.speculaOnLanguage ? window.speculaOnLanguage(draw) : draw();
  };

  const start = () => window.speculaAccount.then(show);
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
  else start();
})();
