const picker = window.capturePicker;
const form = document.querySelector("form");
const sources = document.getElementById("sources");
const status = document.getElementById("status");
const share = document.getElementById("share");

document.getElementById("cancel").addEventListener("click", () => picker.cancel());
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") picker.cancel();
});
form.addEventListener("change", () => { share.disabled = !form.querySelector("[name=source]:checked"); });
form.addEventListener("submit", (event) => {
  event.preventDefault();
  const selected = form.querySelector("[name=source]:checked");
  if (selected) picker.choose(selected.value, document.getElementById("audio").checked);
});

void picker.sources().then((view) => {
  if (!view.sources.length) {
    status.textContent = "Nenhuma tela ou janela disponível.";
    return;
  }
  let screen = 0;
  for (const source of view.sources) {
    const item = document.createElement("label");
    const input = document.createElement("input");
    input.type = "radio";
    input.name = "source";
    input.value = source.id;
    const title = document.createElement("span");
    title.textContent = source.id.startsWith("screen:") ? "Tela " + ++screen : source.name;
    item.append(input, title);
    if (source.image) {
      const image = document.createElement("img");
      image.alt = "";
      image.src = source.image;
      item.append(image);
    }
    sources.append(item);
  }
  document.getElementById("audio-option").hidden = !view.audioAvailable;
  document.getElementById("audio-hint").hidden = !view.audioAvailable;
  status.hidden = true;
}).catch(() => { status.textContent = "Não foi possível listar as fontes."; });

