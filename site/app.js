const toggle = document.querySelector(".toggle");
const nav = document.querySelector("#nav");
const choose = document.querySelector("#choose");
const options = document.querySelector("#options");
const primary = document.querySelector("#primary");
const feedback = document.querySelector("#feedback");
const dialog = document.querySelector("dialog");
let clearNotice;

function showNav(open) {
  nav.classList.toggle("open", open);
  toggle.setAttribute("aria-expanded", open);
  toggle.querySelector("use").setAttribute("href", "assets/icons.svg#" + (open ? "x" : "menu"));
}

function showOptions(open) {
  options.hidden = !open;
  choose.setAttribute("aria-expanded", open);
  if (open) options.querySelector("[aria-pressed=true]").focus({ preventScroll: true });
}

toggle.addEventListener("click", () => showNav(!nav.classList.contains("open")));
choose.addEventListener("click", () => showOptions(options.hidden));
document.addEventListener("click", (event) => {
  if (!event.target.closest(".toggle")) showNav(false);
  if (!event.target.closest(".split")) showOptions(false);
});
document.addEventListener("focusin", (event) => {
  if (!event.target.closest(".split")) showOptions(false);
  if (!event.target.closest("header")) showNav(false);
});
document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  if (!options.hidden) {
    showOptions(false);
    choose.focus();
  }
  if (nav.classList.contains("open")) {
    showNav(false);
    toggle.focus();
  }
});

function notice(message) {
  feedback.textContent = message;
  clearTimeout(clearNotice);
  clearNotice = setTimeout(() => (feedback.textContent = ""), 3000);
}

document.querySelectorAll(".packages section").forEach((row) => {
  const { label, arch, type } = row.dataset;
  const link = row.querySelector("a");
  const size = link.querySelector("small").textContent;
  const option = document.createElement("button");
  const info = document.createElement("small");
  info.textContent = arch + (type === "AppImage" ? "" : " · " + type);
  option.append(label, info);
  option.setAttribute("aria-pressed", primary.href === link.href);
  option.addEventListener("click", () => {
    options.querySelector("[aria-pressed=true]").setAttribute("aria-pressed", false);
    option.setAttribute("aria-pressed", true);
    primary.href = link.href;
    primary.lastChild.textContent = type === "AppImage" ? " AppImage" : " Download " + type;
    primary.setAttribute("aria-label", link.getAttribute("aria-label"));
    document.querySelector("#selection").textContent = [label, arch, size].join(" · ");
    showOptions(false);
    primary.focus({ preventScroll: true });
  });
  options.append(option);

  const code = row.querySelector("code");
  const copy = document.createElement("button");
  copy.setAttribute("aria-label", "Copy " + label + " " + arch + " command");
  const icon = link.querySelector("svg").cloneNode(true);
  const use = icon.querySelector("use");
  use.setAttribute("href", "assets/icons.svg#copy");
  copy.append(icon);
  code.after(copy);
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(code.textContent);
      copy.classList.add("done");
      use.setAttribute("href", "assets/icons.svg#check");
      notice("Command copied");
      setTimeout(() => {
        copy.classList.remove("done");
        use.setAttribute("href", "assets/icons.svg#copy");
      }, 2000);
    } catch {
      window.getSelection().selectAllChildren(code);
      notice("Command selected. Use your device’s Copy action.");
    }
  });
});

document.querySelectorAll("[data-preview]").forEach((link) => {
  link.addEventListener("click", (event) => {
    if (event.ctrlKey || event.metaKey || event.shiftKey || !dialog.showModal) return;
    event.preventDefault();
    document.querySelector("#caption").textContent = link.textContent.trim();
    dialog.querySelector("img").src = link.href;
    dialog.showModal();
  });
});
dialog.querySelector("button").addEventListener("click", () => dialog.close());
dialog.addEventListener("click", (event) => {
  if (event.target === dialog) dialog.close();
});

function openRequirement() {
  if (location.hash === "#requirements") document.querySelector("#requirements").open = true;
}
window.addEventListener("hashchange", openRequirement);
document.querySelector('a[href="#requirements"]').addEventListener("click", () => {
  document.querySelector("#requirements").open = true;
});
openRequirement();

if (matchMedia("(hover:hover) and (prefers-reduced-motion:no-preference)").matches) {
  const hero = document.querySelector(".hero");
  const art = document.querySelector(".art");
  hero.addEventListener("pointermove", (event) => {
    const bounds = hero.getBoundingClientRect();
    art.style.setProperty("--x", (event.clientX / bounds.width - 0.5) * 18 + "px");
    art.style.setProperty("--y", ((event.clientY - bounds.top) / bounds.height - 0.5) * 16 + "px");
  });
  hero.addEventListener("pointerleave", () => art.removeAttribute("style"));
}
