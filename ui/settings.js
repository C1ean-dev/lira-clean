import { audioDefaults, deviceId } from "./audio.js";

const byId = (id) => document.getElementById(id);

export function createSettings(save, changed) {
  const dialog = byId("settings-dialog");
  const form = byId("settings-form");
  const status = byId("settings-status");
  const outputHint = byId("output-hint");
  const sliders = ["volume", "microphone"];
  let profile;
  let saving = false;
  let deviceRead = 0;

  function showLevels() {
    for (const key of sliders) byId("level-" + key).textContent = form.elements[key].value + "%";
  }

  function populate(kind, devices, audio) {
    const select = form.elements[kind];
    const type = kind === "input" ? "audioinput" : "audiooutput";
    const wanted = deviceId(devices, type, audio[kind], audio[kind + "_label"]);
    select.replaceChildren(new Option("Padrão do sistema", ""));
    for (const device of devices.filter((item) => item.kind === type && item.deviceId && item.deviceId !== "default")) {
      const option = new Option(device.label || (kind === "input" ? "Microfone" : "Saída de áudio") + " " + select.length, device.deviceId);
      option.dataset.label = device.label;
      select.append(option);
    }
    if (wanted && !Array.from(select.options).some((option) => option.value === wanted)) {
      const option = new Option(audio[kind + "_label"] || "Dispositivo salvo", wanted);
      option.dataset.label = audio[kind + "_label"];
      select.append(option);
    }
    select.value = wanted;
  }

  function selectedDevices() {
    const selection = {};
    for (const key of ["input", "output"]) {
      const select = form.elements[key];
      selection[key] = select.value;
      selection[key + "_label"] = select.selectedOptions[0]?.dataset.label || "";
    }
    return selection;
  }

  async function listDevices(audio) {
    const read = ++deviceRead;
    const devices = await navigator.mediaDevices?.enumerateDevices().catch(() => []) ?? [];
    if (read !== deviceRead || !dialog.open) return;
    populate("input", devices, audio);
    populate("output", devices, audio);
  }

  byId("settings-open").addEventListener("click", () => {
    if (!profile || dialog.open) return;
    const audio = { ...audioDefaults, ...profile.audio };
    status.textContent = "";
    form.elements.nickname.value = profile.name;
    form.elements.bio.value = profile.bio;
    for (const key of sliders) form.elements[key].value = audio[key];
    for (const key of ["noise", "echo", "attenuation", "sounds"]) form.elements[key].checked = audio[key];
    showLevels();
    dialog.showModal();
    populate("input", [], audio);
    populate("output", [], audio);
    void listDevices(audio);
    form.elements.nickname.focus();
  });
  byId("settings-close").addEventListener("click", () => dialog.close());
  dialog.addEventListener("cancel", (event) => { if (saving) event.preventDefault(); });
  for (const key of sliders) form.elements[key].addEventListener("input", showLevels);
  const supportsOutput = Boolean(HTMLMediaElement.prototype.setSinkId);
  form.elements.output.disabled = !supportsOutput;
  if (!supportsOutput) outputHint.textContent = "O navegador usa a saída padrão do sistema.";
  const pickOutput = byId("settings-output-picker");
  pickOutput.hidden = !navigator.mediaDevices?.selectAudioOutput;
  pickOutput.addEventListener("click", async () => {
    try {
      const device = await navigator.mediaDevices.selectAudioOutput();
      await listDevices({ ...selectedDevices(), output: device.deviceId, output_label: device.label });
    } catch {
      status.textContent = "Seleção da saída de áudio cancelada.";
    }
  });
  byId("settings-devices").addEventListener("click", async () => {
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      const audio = selectedDevices();
      await listDevices(audio).finally(() => stream.getTracks().forEach((track) => track.stop()));
      status.textContent = "Dispositivos atualizados.";
    } catch {
      status.textContent = "Permita o acesso ao microfone para listar os dispositivos.";
    }
  });

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (saving) return;
    const audio = selectedDevices();
    for (const key of sliders) audio[key] = Number(form.elements[key].value);
    for (const key of ["noise", "echo", "attenuation", "sounds"]) audio[key] = form.elements[key].checked;
    const next = {
      name: form.elements.nickname.value.trim(), bio: form.elements.bio.value.trim(),
      audio, avatar: profile.avatar,
    };
    saving = true;
    byId("settings-save").disabled = true;
    byId("settings-close").disabled = true;
    status.textContent = "Salvando…";
    try {
      await save(next);
      profile = next;
      changed(next);
      dialog.close();
    } catch (error) {
      status.textContent = error.message || "Não foi possível salvar as configurações.";
    } finally {
      saving = false;
      byId("settings-save").disabled = false;
      byId("settings-close").disabled = false;
    }
  });

  return {
    update(next) {
      profile = next;
      byId("settings-open").disabled = false;
    },
  };
}

