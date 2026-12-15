let currency = "$";

const balanceEl = document.getElementById("balance");
const itemsEl = document.getElementById("items");
const toastEl = document.getElementById("toast");

document.getElementById("closeBtn").addEventListener("click", () => {
  window.revived.post("close", {});
});

window.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    window.revived.post("close", {});
  }
});

function renderItems(items) {
  itemsEl.innerHTML = "";
  for (const item of items) {
    const btn = document.createElement("button");
    btn.className = "item";
    btn.innerHTML = `
      <div>
        <div class="item-name"></div>
        <div class="item-desc"></div>
      </div>
      <div class="item-price"></div>
    `;
    btn.querySelector(".item-name").textContent = item.name;
    btn.querySelector(".item-desc").textContent = item.desc;
    btn.querySelector(".item-price").textContent = `${currency}${item.price}`;
    btn.addEventListener("click", () => window.revived.post("buy", { id: item.id }));
    itemsEl.appendChild(btn);
  }
}

window.addEventListener("message", (event) => {
  const msg = event.data;
  if (!msg || typeof msg !== "object") return;
  if (msg.type === "__escape") {
    window.revived.post("close", {});
    return;
  }
  if (msg.type === "catalog" && msg.payload) {
    currency = msg.payload.currency || "$";
    balanceEl.textContent = `${currency}${msg.payload.balance ?? 0}`;
    toastEl.textContent = "";
    renderItems(msg.payload.items || []);
  } else if (msg.type === "receipt" && msg.payload) {
    if (typeof msg.payload.balance === "number") {
      balanceEl.textContent = `${currency}${msg.payload.balance}`;
    }
    toastEl.textContent = msg.payload.message || "";
    toastEl.className = msg.payload.ok ? "toast" : "toast err";
  }
});
