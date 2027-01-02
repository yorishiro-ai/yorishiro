"use strict";

const challenge = new URLSearchParams(location.hash.slice(1)).get("challenge");
const form = document.querySelector("#login");
const status = document.querySelector("#status");
const button = form.querySelector("button");

// A disabled fieldset is neither validated nor submitted.
form.addEventListener("change", () => {
  const root = form.elements.principal.value === "root";
  for (const [id, used] of [["#iam-fields", !root], ["#root-fields", root]]) {
    const fields = document.querySelector(id);
    fields.hidden = fields.disabled = !used;
  }
});

async function post(path, data) {
  const response = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(data),
    mode: "same-origin",
    redirect: "error",
  });
  if (!response.ok) throw new Error("Request rejected");
  return response.json();
}

if (challenge && /^[A-Za-z0-9_-]{43}$/.test(challenge)) {
  form.hidden = false;
  status.textContent = "Sign in to approve a 15-minute client session.";
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    button.disabled = true;
    try {
      const { principal, ...credentials } = Object.fromEntries(new FormData(form));
      const login = await post(`../web/${principal === "root" ? "root" : "tenant"}/login`, credentials);
      const { code } = await post("./approve", { challenge, user_id: login.user_id });
      document.querySelector("#code").value = code;
      document.querySelector("#result").hidden = false;
      form.hidden = true;
      status.textContent = "Paste this code in the terminal within two minutes.";
    } catch {
      status.textContent = "Sign-in or approval failed. Check your credentials and try again.";
    } finally {
      form.elements.password.value = "";
      button.disabled = false;
    }
  });
}
