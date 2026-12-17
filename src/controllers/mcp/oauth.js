"use strict";

const params = new URLSearchParams(location.search);
const form = document.querySelector("#login");
const status = document.querySelector("#status");
const button = form.querySelector("button");
const callback = new URL(params.get("redirect_uri"));
const destination = callback.origin === "null" ? `${callback.protocol}//${callback.host}` : callback.origin;
document.querySelector("#callback").textContent = `Authorization sends a one-time code to ${destination}. Continue only if you trust this destination.`;
form.hidden = false;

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

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  button.disabled = true;
  try {
    const login = await post("/auth/web/tenant/login", Object.fromEntries(new FormData(form)));
    const { redirect } = await post("/auth/mcp/approve", {
      client_id: params.get("client_id"),
      redirect_uri: params.get("redirect_uri"),
      code_challenge: params.get("code_challenge"),
      state: params.get("state"),
      user_id: login.user_id,
    });
    location.assign(redirect);
  } catch {
    status.textContent = "Sign-in or authorization failed. Check your IAM user credentials and try again.";
  } finally {
    form.elements.password.value = "";
    button.disabled = false;
  }
});
