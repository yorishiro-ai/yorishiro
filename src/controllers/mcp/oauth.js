"use strict";

const params = new URLSearchParams(location.search);
const form = document.querySelector("#login");
const status = document.querySelector("#status");
const button = form.querySelector("button");
const destination = params.get("redirect_uri");
document.querySelector("#callback").textContent = `Authorization sends a one-time code to ${destination}. Continue only if you trust this destination.`;
const reuse = document.querySelector("#reuse");
function showLogin() {
  form.hidden = false;
}
const ticket = new URLSearchParams(location.hash.slice(1)).get("approval");
if (ticket && params.get("client_id")?.startsWith("YKIA")) {
  history.replaceState(null, "", location.pathname + location.search);
  reuse.textContent = "Approve connection";
  reuse.hidden = false;
  reuse.onclick = async () => {
    reuse.disabled = true;
    try {
      const { redirect } = await post("./approve-link", {
        request_query: location.search.slice(1),
        ticket,
      });
      location.assign(redirect);
    } catch {
      status.textContent = "Approval failed. Request a new approval link.";
    }
  };
} else if (params.get("client_id")?.startsWith("YKIA")) {
  fetch("./session", { mode: "same-origin", redirect: "error", cache: "no-store" })
    .then(response => response.ok ? response.json() : null)
    .then(actor => {
      if (!actor?.authenticated || !actor.user_id || actor.tenant_root) {
        showLogin();
        return;
      }
      reuse.textContent = `Connect as ${actor.yrn}`;
      reuse.hidden = false;
      reuse.onclick = async () => {
        reuse.disabled = true;
        try {
          await approve(actor.user_id);
        } catch {
          status.textContent = "Sign in as the owner of this access key.";
          reuse.hidden = true;
          showLogin();
        }
      };
    }).catch(showLogin);
} else {
  showLogin();
}

async function approve(user_id) {
  const { redirect } = await post("./approve", {
    client_id: params.get("client_id"),
    redirect_uri: destination,
    code_challenge: params.get("code_challenge"),
    state: params.get("state"),
    resource: params.get("resource"),
    user_id,
  });
  location.assign(redirect);
}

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

// A disabled fieldset is neither validated nor submitted.
form.addEventListener("change", () => {
  const root = form.elements.principal.value === "root";
  for (const [id, used] of [["#iam-fields", !root], ["#root-fields", root]]) {
    const fields = document.querySelector(id);
    fields.hidden = fields.disabled = !used;
  }
});

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  button.disabled = true;
  try {
    const { principal, ...credentials } = Object.fromEntries(new FormData(form));
    const login = await post(`/auth/web/${principal === "root" ? "root" : "tenant"}/login`, credentials);
    await approve(login.user_id);
  } catch {
    status.textContent = "Connection failed. Check your credentials.";
  } finally {
    form.elements.password.value = "";
    button.disabled = false;
  }
});
