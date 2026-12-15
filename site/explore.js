(() => {
  const $ = (selector) => document.querySelector(selector);
  const viewer = $("#viewer");
  const reader = $("#reader");
  const demo = $("#demo");
  const github = "https://github.com/loftyabhi/oxiflash/blob/main/";
  const cards = [...document.querySelectorAll(".capture")];
  let filtered = cards;
  let slides = [];
  let slide = 0;
  const stage = $("#stage");
  const image = stage.querySelector("img");

  function expandGallery(expanded) {
    cards.forEach((card) => {
      const i = filtered.indexOf(card);
      card.hidden = i < 0 || (!expanded && i >= 6);
    });
    const show = $("#show-all");
    show.hidden = filtered.length <= 6;
    show.textContent = expanded ? "Show fewer" : "Show all " + filtered.length + " screenshots";
    show.setAttribute("aria-expanded", expanded);
    $("#capture-count").textContent = cards.filter((card) => !card.hidden).length + " of " + filtered.length;
  }

  $(".filters").addEventListener("click", (event) => {
    const button = event.target.closest("[data-filter]");
    if (!button) return;
    $(".filters [aria-pressed=true]").setAttribute("aria-pressed", false);
    button.setAttribute("aria-pressed", true);
    const tag = button.dataset.filter;
    filtered = cards.filter((card) => tag === "all" || card.dataset.tags.split(" ").includes(tag));
    expandGallery(false);
  });
  $("#show-all").addEventListener("click", (event) => {
    const expand = event.currentTarget.getAttribute("aria-expanded") === "false";
    expandGallery(expand);
    if (expand) filtered[6].focus();
    else $("#evidence").scrollIntoView();
  });
  expandGallery(false);

  function zoom(active) {
    stage.classList.toggle("zoomed", active);
    $("#zoom").setAttribute("aria-label", active ? "Zoom out" : "Zoom in");
    $("#zoom use").setAttribute("href", "assets/icons.svg#" + (active ? "zoom-out" : "zoom-in"));
    stage.scrollLeft = (stage.scrollWidth - stage.clientWidth) / 2;
    stage.scrollTop = (stage.scrollHeight - stage.clientHeight) / 2;
  }
  function move(amount) {
    slide = (slide + amount + slides.length) % slides.length;
    const card = slides[slide];
    image.alt = $("#caption").textContent = card.querySelector("strong").textContent;
    $("#context").textContent = card.querySelector("small").textContent;
    image.src = $("#original").href = card.href;
    $("#position").textContent = slide + 1 + " / " + slides.length;
    zoom(false);
  }
  $("#prev").onclick = () => move(-1);
  $("#next").onclick = () => move(1);
  $("#zoom").onclick = image.onclick = () => zoom(!stage.classList.contains("zoomed"));
  viewer.addEventListener("keydown", (event) => {
    if (stage.classList.contains("zoomed")) return;
    if (event.key === "ArrowLeft") move(-1);
    if (event.key === "ArrowRight") move(1);
  });
  let start;
  stage.addEventListener("touchstart", (e) => (start = e.touches.length === 1 ? e.touches[0] : null));
  stage.addEventListener("touchend", (e) => {
    if (!start || stage.classList.contains("zoomed")) return;
    const dx = e.changedTouches[0].clientX - start.clientX;
    const dy = e.changedTouches[0].clientY - start.clientY;
    if (Math.abs(dx) > Math.max(50, Math.abs(dy) * 1.5)) move(dx < 0 ? 1 : -1);
    start = null;
  });

  // Keep file URLs shareable. The browser Back button returns to the original scroll position.
  const files = $("#files");
  const page = $("#page");
  const jump = $("#jump");
  const query = $("#query");
  const cache = new Map();
  let current,
    headings,
    hits = [],
    hit = 0;

  function selectMatch(step) {
    if (!hits.length) return;
    hits[hit].classList.remove("current");
    hit = (hit + step + hits.length) % hits.length;
    hits[hit].classList.add("current");
    hits[hit].scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    $("#matches").textContent = hit + 1 + "/" + hits.length;
  }
  function findText() {
    for (const mark of hits) mark.replaceWith(mark.textContent);
    page.normalize();
    hits = [];
    hit = 0;
    const term = query.value.trim().toLowerCase();
    $("#matches").textContent = term ? "0 matches" : "";
    if (term) {
      const walker = document.createTreeWalker(page, NodeFilter.SHOW_TEXT);
      const nodes = [];
      while (walker.nextNode()) nodes.push(walker.currentNode);
      for (const node of nodes) {
        const text = node.data.toLowerCase();
        let at = text.indexOf(term),
          from = 0;
        if (at === -1) continue;
        const fragment = document.createDocumentFragment();
        while (at !== -1) {
          const mark = document.createElement("mark");
          mark.textContent = node.data.slice(at, at + term.length);
          hits.push(mark);
          fragment.append(node.data.slice(from, at), mark);
          from = at + term.length;
          at = text.indexOf(term, from);
        }
        fragment.append(node.data.slice(from));
        node.replaceWith(fragment);
      }
      selectMatch(0);
    }
    $("#previous-match").disabled = $("#next-match").disabled = hits.length < 2;
  }
  query.oninput = findText;
  query.onkeydown = (e) => {
    if (e.key === "Enter") selectMatch(e.shiftKey ? -1 : 1);
  };
  $("#previous-match").onclick = () => selectMatch(-1);
  $("#next-match").onclick = () => selectMatch(1);
  jump.onchange = () => {
    if (!jump.value) page.scrollTop = 0;
    else headings[jump.value].scrollIntoView({ block: "start", behavior: "instant" });
  };

  const narrow = window.matchMedia("(max-width:740px)");
  function layoutTables() {
    for (const table of page.querySelectorAll("table")) {
      const columns = table.querySelectorAll("th").length;
      table.classList.toggle("wide", columns >= (narrow.matches ? 3 : 6));
    }
  }
  narrow.addEventListener("change", layoutTables);

  const trail = [];
  const previousFile = $("#return-file");
  previousFile.onclick = () => {
    const previous = trail.pop();
    read(previous.key, previous.offset);
  };
  async function loadFile(key, offset = 0) {
    files.value = key;
    if (!files.value) return;
    if (!reader.open) {
      trail.length = 0;
      reader.showModal();
    }
    previousFile.hidden = trail.length === 0;
    current = null;
    $("#copy-text").disabled = query.disabled = true;
    page.textContent = "Opening file…";
    $("#copy-status").textContent = $("#file-path").textContent = query.value = "";
    hits = [];
    findText();
    jump.hidden = true;
    $("#github-file").href = files.selectedOptions[0].dataset.url;
    try {
      if (!cache.has(key)) {
        const response = await fetch("library/" + key + ".json");
        if (!response.ok) throw new Error("File unavailable");
        cache.set(key, await response.json());
      }
      if (key !== files.value || !reader.open) return;
      current = cache.get(key);
      $("#file-path").textContent = current.path;
      $("#github-file").href = github + current.path;
      if (current.html) {
        // Only the build's Markdown renderer emits HTML. Raw HTML is disabled.
        page.innerHTML = current.html;
        for (const table of page.querySelectorAll("table")) {
          const cols = table.querySelectorAll("th");

          for (const row of table.tBodies[0]?.rows || []) {
            [...row.cells].forEach((cell, i) => (cell.dataset.label = cols[i].textContent));
          }
        }
        layoutTables();
        for (const link of page.querySelectorAll("a:not([data-read], [data-preview])")) {
          link.target = "_blank";
          link.rel = "noopener";
        }
      } else {
        const code = document.createElement("pre");
        code.textContent = current.raw;
        page.replaceChildren(code);
      }
      headings = [...page.querySelectorAll("h2,h3")];
      jump.hidden = !headings.length;
      jump.replaceChildren(new Option("Jump to section", ""));
      headings.forEach((h, i) => jump.add(new Option(h.textContent, i)));
      $("#copy-text").disabled = query.disabled = false;
      page.scrollTop = offset;
    } catch {
      if (key !== files.value) return;
      page.textContent = "Couldn’t open this file. Retry or use the GitHub link above.";
      const retry = document.createElement("button");
      retry.textContent = "Retry";
      retry.onclick = () => loadFile(key);
      page.append(retry);
    }
  }

  function read(key, offset = 0) {
    if (!key || ![...files.options].some((option) => option.value === key)) return;
    if (!reader.open) history.pushState({ reader: true }, "", "#read/" + key);
    else history.replaceState(history.state, "", "#read/" + key);
    loadFile(key, offset);
  }
  files.onchange = () => read(files.value);
  function restoreReader() {
    if (location.hash.startsWith("#read/")) loadFile(location.hash.slice(6));
    else if (reader.open) reader.close();
  }
  window.addEventListener("hashchange", restoreReader);
  reader.addEventListener("close", () => {
    if (!location.hash.startsWith("#read/")) return;
    if (history.state?.reader) history.back();
    else history.replaceState(null, "", location.pathname + location.search);
  });
  restoreReader();

  $("#copy-text").onclick = async () => {
    try {
      await navigator.clipboard.writeText(current.raw);
      $("#copy-status").textContent = "Copied";
    } catch {
      window.getSelection().selectAllChildren(page);
      $("#copy-status").textContent = "Selected · use Copy";
    }
  };
  function changePaper(light) {
    reader.classList.toggle("paper", light);
    $("#paper").setAttribute("aria-pressed", light);
    $("#paper use").setAttribute("href", "assets/icons.svg#" + (light ? "moon" : "sun"));
  }
  try {
    changePaper(localStorage.getItem("oxiflash-paper") === "light");
  } catch {}
  $("#paper").onclick = () => {
    changePaper(!reader.classList.contains("paper"));
    try {
      localStorage.setItem("oxiflash-paper", reader.classList.contains("paper") ? "light" : "dark");
    } catch {}
  };

  const translations = JSON.parse($("#translations").textContent);
  if (!cards.length) {
    for (const control of document.querySelectorAll("[data-demo],.filters,.gallery-end")) control.hidden = true;
  }
  const presets = [
    ["Win11_24H2.iso", "GPT", "UEFI", "NTFS"],
    ["Linux Mint 22.3.iso", "MBR", "BIOS", "FAT32"],
    ["FreeDOS 1.4", "MBR", "BIOS", "FAT32"],
  ];
  let timer;
  function demoReady() {
    clearInterval(timer);
    const labels = translations[$("#locale").value];
    $("#example").lang = $("#locale").value;
    const fields = $("#example dl");
    fields.replaceChildren();
    const values = ["USB · 32 GB", ...presets[$("#preset").selectedIndex]];
    ["Device", "Boot selection", "Partition scheme", "Target system", "File system"].forEach((key, i) => {
      const row = document.createElement("div");
      const title = document.createElement("dt");
      const detail = document.createElement("dd");
      title.textContent = labels[key];
      detail.textContent = values[i];
      row.append(title, detail);
      fields.append(row);
    });
    $("#example progress").value = 0;
    $("#example span").textContent = labels.Ready;
    $("#start").disabled = false;
    $("#start").textContent = labels.START;
  }
  $("#locale").onchange = $("#preset").onchange = demoReady;
  demo.addEventListener("close", () => clearInterval(timer));
  $("#start").onclick = () => {
    const labels = translations[$("#locale").value];
    const status = $("#example span");
    const bar = $("#example progress");
    $("#start").disabled = true;
    status.textContent = labels["Preparing installer"];
    bar.value = 0;
    timer = setInterval(() => {
      bar.value += 5;
      if (bar.value === 80) status.textContent = labels.Written;
      if (bar.value === 100) {
        status.textContent = labels.Verified;
        clearInterval(timer);
        $("#start").disabled = false;
      }
    }, 140);
  };

  document.addEventListener("click", (event) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = event.target.closest("a");
    if (link?.matches(".capture,[data-preview]")) {
      const card = cards.find((item) => item.href === link.href);
      if (!card) return;
      event.preventDefault();
      slides = link.matches(".capture") ? filtered : cards;
      slide = slides.indexOf(card);
      move(0);
      viewer.showModal();
    } else if (link?.dataset.read) {
      if (!files.options.length) return;
      event.preventDefault();
      if (reader.open) trail.push({ key: files.value, offset: page.scrollTop });
      read(link.dataset.read);
    } else if (event.target.closest("[data-demo]")) {
      demoReady();
      demo.showModal();
    } else if (event.target.closest("[data-close]")) {
      event.target.closest("dialog").close();
    } else if (event.target.matches("dialog")) {
      const box = event.target.getBoundingClientRect();
      if (
        event.clientX < box.left ||
        event.clientX > box.right ||
        event.clientY < box.top ||
        event.clientY > box.bottom
      )
        event.target.close();
    }
  });
})();
