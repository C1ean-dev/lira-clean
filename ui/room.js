import { createCall } from "./call.js";
import { createSettings } from "./settings.js";
import { parseLiraInvite, LiraSpaceClient } from "./lira-bridge.js";

const byId = (id) => document.getElementById(id);
const call = createCall();
const panelToggle = byId("toggle-group-panel");
const usersToggle = byId("toggle-users-panel");

function connectPanel(toggle, other, panel, focus) {
  toggle.addEventListener("click", () => {
    const open = toggle.getAttribute("aria-expanded") === "false";
    toggle.setAttribute("aria-expanded", String(open));
    if (open) {
      other.setAttribute("aria-expanded", "false");
      focus();
    }
  });
  panel.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && toggle.offsetWidth && toggle.getAttribute("aria-expanded") === "true") {
      toggle.setAttribute("aria-expanded", "false");
      toggle.focus();
    }
  });
}

connectPanel(panelToggle, usersToggle, byId("group-panel"), () => {
  if (friendsOpen) byId("friend-lists").querySelector("button")?.focus();
  else byId("channels").querySelector('[aria-current="page"]')?.focus();
});
connectPanel(usersToggle, panelToggle, byId("users-panel"), () => byId("users-panel").focus());

const themes = [
  { key: "night", label: "Noite" },
  { key: "day", label: "Dia" },
  { key: "nature", label: "Natureza" },
];
const themeButton = byId("theme");
const maxMessage = 500;
let activeTheme = 0;

function themeLabel() {
  const current = themes[activeTheme].label;
  const next = themes[(activeTheme + 1) % themes.length].label;
  const label = `Tema ${current}. Alternar para ${next}.`;
  themeButton.setAttribute("aria-label", label);
  themeButton.title = label;
}

function setTheme(index) {
  const theme = themes[index];
  activeTheme = index;
  document.documentElement.dataset.theme = theme.key;
  for (const icon of themeButton.querySelectorAll("[data-icon]")) {
    icon.toggleAttribute("hidden", icon.dataset.icon !== theme.key);
  }
  themeLabel();
  try {
    localStorage.setItem("lira-theme", theme.key);
  } catch {
    // Theme switching works even when storage is blocked.
  }
}

themeLabel();
themeButton.addEventListener("click", () => setTheme((activeTheme + 1) % themes.length));
try {
  const saved = themes.findIndex((theme) => theme.key === localStorage.getItem("lira-theme"));
  if (saved > 0) setTheme(saved);
} catch {
  // Keep the default theme when storage is blocked.
}

const draft = byId("draft");
const send = byId("send");
const log = byId("messages");
const scroller = byId("chat-scroll");
let online = false;
let sending = false;
let localId;
let previousAddresses;
let previousMembers;
let currentRefresh;
let selectedGroup;
let renderedGroup;
let selectedChannel = "geral";
let renderedChannel;
let previousChannels;
let previousCallRoster;
let savingChannel = false;
const channelForm = byId("channel-form");
const channelInput = byId("channel-code");
const createChannel = byId("create-channel");
let previousGroups;
const drafts = new Map();
const groupDialog = byId("group-dialog");
const groupName = byId("group-name");
const groupCode = byId("group-code");
const groupError = byId("group-error");
const saveGroup = byId("save-group");
let creatingGroup = true;
let autoCode = true;
let savingGroup = false;
let friendsOpen = false;
let selectedFriend;
let currentFriend;
let contacts = new Map();
let previousFriends;
let previousProfile;
let personTarget;
let inviting = false;
let friendAction = false;
const privateMessageIds = new Map();
const home = byId("friends-home");
const workspace = home.closest(".workspace");
const friendsStatus = byId("friends-status");
const personDialog = byId("person-dialog");
const liraSpaces = new Map();
let localGroupsCache = [];
const SAVED_LIRA_SPACES_KEY = "lira-saved-spaces";

function getCombinedGroups(localGroups = []) {
  const combined = [...localGroups];
  for (const [code, client] of liraSpaces.entries()) {
    if (!combined.some((g) => g.code === code)) {
      combined.push({
        code,
        name: client.spaceName || `Espaço ${client.roomCode.slice(0, 8)}`,
      });
    }
  }
  return combined;
}

function saveLiraSpaces() {
  try {
    const list = [];
    for (const [code, client] of liraSpaces.entries()) {
      list.push({ code, invite: client.invite });
    }
    localStorage.setItem(SAVED_LIRA_SPACES_KEY, JSON.stringify(list));
  } catch {}
}

function joinLiraSpace(invite, spaceGroupCode) {
  if (liraSpaces.has(spaceGroupCode)) {
    return liraSpaces.get(spaceGroupCode);
  }
  const client = new LiraSpaceClient({
    invite,
    nickname: byId("local-name").textContent || "Lira Clean",
    onSnapshot: () => {
      if (selectedGroup === spaceGroupCode) {
        renderLiraSpaceSnapshot(client);
      }
    },
    onChatMessage: (chat) => {
      if (selectedGroup === spaceGroupCode && client.selectedChannelCode === (chat.channelId || "corredor")) {
        renderLiraMessages(client);
      }
    },
    onStatus: (statusText) => {
      if (selectedGroup === spaceGroupCode) {
        byId("group-status").textContent = statusText;
      }
    },
  });

  liraSpaces.set(spaceGroupCode, client);
  client.connect();
  saveLiraSpaces();
  return client;
}

function restoreLiraSpaces() {
  try {
    const raw = localStorage.getItem(SAVED_LIRA_SPACES_KEY);
    if (!raw) return;
    const list = JSON.parse(raw);
    if (Array.isArray(list)) {
      for (const item of list) {
        if (item?.invite?.room) {
          const spaceGroupCode = item.code || ("lira:" + item.invite.room.toLowerCase());
          joinLiraSpace(item.invite, spaceGroupCode);
        }
      }
    }
  } catch {}
}

function renderLiraMessages(client) {
  const channelCode = client.selectedChannelCode;
  const channelMessages = client.messages.get(channelCode) || [];
  const mapped = channelMessages.map((msg, index) => ({
    sequence: index + 1,
    author: {
      id: msg.senderId,
      name: msg.senderName || "Participante",
    },
    text: msg.text,
    mine: msg.senderId === client.peerId,
  }));
  renderMessages(mapped);
}

function renderLiraSpaceSnapshot(client) {
  if (friendsOpen) return;
  if (selectedChannel !== client.selectedChannelCode) {
    showConversation(client.spaceGroupCode, client.selectedChannelCode);
  }
  setChannelLabels(client.selectedChannelCode);
  online = true;
  setNodeState("online", client.connected ? "Conectado ao espaço Lira" : (client.statusText || "Conectando ao espaço Lira…"));
  renderedGroup = client.spaceGroupCode;
  renderedChannel = client.selectedChannelCode;
  call.setGroup(client.spaceGroupCode, client.peerId || localId, true, client.selectedChannelCode);

  renderGroups(getCombinedGroups(localGroupsCache));
  renderChannels(client.channels);

  const callMembers = [];
  if (client.isCallActive) {
    callMembers.push({
      id: client.peerId,
      name: client.nickname,
      channel: client.selectedChannelCode,
    });
    for (const [peerId] of client.mediaCalls) {
      const p = client.remotePlayers.get(peerId);
      callMembers.push({
        id: peerId,
        name: p?.name || peerId,
        channel: client.selectedChannelCode,
      });
    }
  }
  renderCallRoster(callMembers);

  byId("active-group-name").textContent = client.spaceName;
  byId("room-code").textContent = client.roomCode;
  byId("group-status").textContent = client.statusText;
  setGroupControls();
  createChannel.disabled = true;

  const localMember = {
    id: client.peerId || "local",
    name: client.nickname,
  };
  const peerMembers = [];
  for (const [id, player] of client.remotePlayers) {
    const ch = client.channelFor(player);
    const zoneName = ch ? ch.name : "Sala privada";
    peerMembers.push({
      id,
      name: `${player.name || "Participante"} [${zoneName}]`,
    });
  }
  renderMembers(localMember, peerMembers);

  renderAddresses([
    `Espaço: ${client.roomCode}`,
    `Sinalização: ${client.signalingHost}`,
    `Canal ativo: #${client.selectedChannelCode}`,
  ], false);

  byId("empty-title").textContent = "Ainda sem mensagens";
  byId("empty-copy").textContent = "Envie uma mensagem para as pessoas nesta sala do espaço.";
  renderLiraMessages(client);
  syncComposer();
}
const settings = createSettings(
  (profile) => post("/api/profile", profile, "Não foi possível salvar o perfil."),
  applyProfile,
);
const compact = matchMedia("(max-width: 680px)");
function moveProfile() {
  byId(compact.matches ? "profile-rail" : "profile-slot").append(byId("profile-dock"));
}
compact.addEventListener("change", moveProfile);
moveProfile();

function setProfileName(name) {
  const label = byId("local-name");
  if (label.textContent === name) return;
  label.textContent = name;
  byId("local-avatar").textContent = avatar(name).textContent;
}

function applyProfile(profile) {
  const key = JSON.stringify(profile);
  if (previousProfile === key) return;
  previousProfile = key;
  setProfileName(profile.name);
  settings.update(profile);
  call.setAudio(profile.audio);
}

function openPerson(member) {
  if (personDialog.open || inviting) return;
  personTarget = member;
  byId("person-title").textContent = member.name;
  const contact = contacts.get(member.id);
  const state = contact?.relationship;
  byId("person-status").textContent = state === "friend" ? (contact.card.bio || "Vocês já são amigos.")
    : state === "incoming" ? "Esta pessoa já enviou uma solicitação. Abra Amizades para aceitar."
    : state === "outgoing" ? "Aguardando resposta à solicitação enviada."
    : "Envie uma solicitação para conversar em particular.";
  byId("person-invite").hidden = state === "friend" || state === "incoming";
  byId("person-invite").textContent = state === "outgoing"
    ? "Reenviar solicitação" : "Enviar solicitação de amizade";
  personDialog.showModal();
}

byId("person-close").addEventListener("click", () => personDialog.close());
personDialog.addEventListener("cancel", (event) => { if (inviting) event.preventDefault(); });
byId("person-invite").addEventListener("click", async () => {
  if (!personTarget || inviting) return;
  inviting = true;
  byId("person-invite").disabled = true;
  byId("person-close").disabled = true;
  try {
    await post("/api/social", { action: "invite", peer: personTarget.id }, "Não foi possível enviar a solicitação.");
    byId("person-status").textContent = "Solicitação de amizade enviada.";
    byId("person-invite").hidden = true;
    byId("person-close").focus();
    void refresh();
  } catch (error) {
    byId("person-status").textContent = error.message;
  } finally {
    inviting = false;
    byId("person-close").disabled = false;
    byId("person-invite").disabled = false;
  }
});

function conversationKey() {
  if (friendsOpen) return selectedFriend ? "dm/" + selectedFriend : undefined;
  return selectedGroup ? draftKey(selectedGroup, selectedChannel) : undefined;
}

function saveDraft() {
  const key = conversationKey();
  if (key) drafts.set(key, draft.value);
}

function resetChat(key) {
  draft.value = drafts.get(key) ?? "";
  log.replaceChildren();
  byId("chat-empty").hidden = false;
  sendError = "";
}

function showFriends(peer) {
  call.setLiraClient(null);
  saveDraft();
  currentRefresh = undefined;
  friendsOpen = true;
  selectedFriend = peer;
  currentFriend = undefined;
  previousFriends = undefined;
  workspace.dataset.view = "friends";
  home.setAttribute("aria-current", "page");
  for (const button of byId("groups").querySelectorAll("[aria-current]")) button.removeAttribute("aria-current");
  byId("active-group-name").textContent = "Amizades";
  byId("group-panel").setAttribute("aria-label", "Painel de amizades");
  panelToggle.setAttribute("aria-label", "Painel de amizades");
  panelToggle.title = "Painel de amizades";
  byId("friends-panel").hidden = false;
  byId("friends-panel").previousElementSibling.hidden = true;
  usersToggle.setAttribute("aria-expanded", "false");
  byId("conversation-marker").textContent = "@";
  byId("friend-bio").hidden = true;
  byId("active-channel-name").textContent = peer ? (contacts.get(peer)?.card.name ?? "Conversa privada") : "Amizades";
  byId("empty-title").textContent = "Conversas privadas";
  byId("empty-copy").textContent = "Escolha uma amizade para conversar.";
  byId("draft-label").textContent = "Mensagem privada";
  byId("chat-log").setAttribute("aria-label", "Mensagens privadas");
  draft.placeholder = "Mensagem privada";
  call.setGroup(peer ? "dm/" + peer : undefined, localId, false);
  resetChat(conversationKey());
  friendsStatus.textContent = "";
  renderFriends();
  if (!peer && compact.matches) panelToggle.setAttribute("aria-expanded", "true");
  if (peer && compact.matches) panelToggle.setAttribute("aria-expanded", "false");
  syncComposer();
  void refresh();
}

home.addEventListener("click", () => showFriends());

async function acceptFriend(contact) {
  if (friendAction) return;
  friendAction = true;
  previousFriends = undefined;
  renderFriends();
  try {
    await post("/api/social", { action: "accept", peer: contact.id }, "Não foi possível aceitar a solicitação.");
    if (friendsOpen) {
      showFriends(contact.id);
      friendsStatus.textContent = "Solicitação aceita.";
    }
  } catch (error) {
    friendsStatus.textContent = error.message;
  } finally {
    friendAction = false;
    previousFriends = undefined;
    if (friendsOpen) renderFriends();
  }
}

function renderFriends() {
  const items = [...contacts.values()].sort((a, b) => a.card.name.localeCompare(b.card.name, "pt-BR"));
  const key = JSON.stringify([selectedFriend, items]);
  if (previousFriends === key) return;
  previousFriends = key;
  byId("friends-empty").hidden = items.length > 0;
  const sections = [
    ["Solicitações recebidas", items.filter((contact) => contact.relationship === "incoming")],
    ["Online", items.filter((contact) => contact.relationship === "friend" && contact.online)],
    ["Offline", items.filter((contact) => contact.relationship === "friend" && !contact.online)],
    ["Solicitações enviadas", items.filter((contact) => contact.relationship === "outgoing")],
  ];
  const lists = byId("friend-lists");
  const focus = lists.contains(document.activeElement) ? document.activeElement.dataset.friend : undefined;
  lists.replaceChildren(...sections.filter(([, entries]) => entries.length > 0).map(([label, entries]) => {
    const section = element("section", "friend-section");
    const list = element("ul", "friend-list");
    list.setAttribute("aria-label", label);
    for (const contact of entries) {
      const item = element("li");
      const { card, relationship } = contact;
      if (relationship === "outgoing") {
        item.append(element("span", "friend-pending", card.name));
      } else {
        const button = element("button", "friend-button");
        button.type = "button";
        button.dataset.friend = contact.id;
        button.append(avatar(card.name), element("span", "friend-name", card.name));
        if (relationship === "incoming") {
          button.append(element("span", "friend-tag", "Aceitar"));
          button.append(element("span", "sr-only", "solicitação de amizade"));
          button.disabled = !contact.online || friendAction;
          button.addEventListener("click", () => void acceptFriend(contact));
        } else {
          if (contact.id === selectedFriend) button.setAttribute("aria-current", "page");
          if (contact.in_call) button.append(element("span", "friend-tag", "Em chamada"));
          button.addEventListener("click", () => {
            if (selectedFriend !== contact.id) showFriends(contact.id);
            if (compact.matches) byId("chat").focus();
          });
        }
        item.append(button);
        if (focus === contact.id) requestAnimationFrame(() => button.isConnected && button.focus());
      }
      list.append(item);
    }
    section.append(element("h3", "label", label), list);
    return section;
  }));
}

function renderSocial(view, renderConversation) {
  localId = view.local;
  applyProfile(view.profile);
  contacts = new Map(view.contacts.map((contact) => [contact.id, contact]));
  home.toggleAttribute("data-pending", view.contacts.some((contact) => contact.relationship === "incoming"));
  if (!renderConversation) return;
  online = true;
  setNodeState("online", "Nó local ativo");
  setGroupControls();
  renderFriends();
  const contact = contacts.get(selectedFriend);
  currentFriend = contact?.relationship === "friend" ? contact : undefined;
  if (currentFriend) {
    const { card, online, in_call: inCall } = contact;
    byId("active-channel-name").textContent = card.name;
    byId("empty-title").textContent = "Conversa com " + card.name;
    const bio = byId("friend-bio");
    bio.hidden = !card.bio;
    bio.textContent = card.bio;
    byId("empty-copy").textContent = online ? "Dê um oi para começar a conversa." : "Esta amizade está offline.";
    call.setGroup("dm/" + contact.id, localId, online, undefined, inCall);
    renderMessages(view.messages.map((message) => ({
      ...message,
      author: message.mine ? { name: view.profile.name, id: localId } : { name: card.name, id: contact.id },
    })));
  }
  syncComposer();
}

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function avatar(name) {
  const node = element("span", "avatar", Array.from(name)[0].toUpperCase());
  node.setAttribute("aria-hidden", "true");
  return node;
}

function renderMembers(local, peers) {
  const key = JSON.stringify([local, ...peers]);
  if (key === previousMembers) return;
  previousMembers = key;
  byId("member-count").textContent = peers.length === 0 ? "Só você" : `${peers.length + 1} pessoas`;
  byId("presence-empty").hidden = peers.length !== 0;
  byId("presence-empty").textContent = "Aguardando mais alguém entrar no grupo.";
  const list = byId("members");
  list.hidden = false;
  list.replaceChildren(...[local, ...peers].map((member) => {
    const item = element("li", "person");
    const name = element("span", "", member.name);
    if (member.id === local.id) name.append(element("em", "", " (você)"));
    if (member.id === local.id) {
      item.append(element("span", "person-dot"), name);
    } else {
      const button = element("button", "person-button");
      button.type = "button";
      button.title = "Opções de amizade";
      button.append(element("span", "person-dot"), name);
      button.addEventListener("click", () => openPerson(member));
      item.addEventListener("contextmenu", (event) => {
        event.preventDefault();
        openPerson(member);
      });
      item.append(button);
      item.classList.add("person-action");
    }
    return item;
  }));
}

function renderAddresses(addresses, discovery) {
  const key = JSON.stringify([discovery, ...addresses]);
  if (key === previousAddresses) return;
  previousAddresses = key;
  byId("discovery").textContent = discovery ? "Descoberta local ativa." : "Descoberta local desativada.";
  const list = byId("addresses");
  list.replaceChildren(...addresses.map((address) => {
    const item = element("div", "address");
    const button = element("button", "", "Copiar endereço");
    button.type = "button";
    button.setAttribute("aria-label", `Copiar endereço ${address}`);
    button.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(address);
        byId("copy-status").textContent = "Endereço copiado.";
      } catch {
        byId("copy-status").textContent = "Selecione e copie o endereço acima.";
      }
    });
    item.append(element("code", "", address), button);
    return item;
  }));
}

function renderMessages(messages) {
  const follow = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 40;
  const firstSequence = messages[0]?.sequence ?? Infinity;
  const lastSequence = Number(log.lastElementChild?.dataset.sequence ?? 0);
  while (log.firstElementChild && Number(log.firstElementChild.dataset.sequence) < firstSequence) {
    log.firstElementChild.remove();
  }
  for (const message of messages) {
    if (message.sequence <= lastSequence) continue;
    const item = element("li", "message");
    item.dataset.sequence = message.sequence;
    const body = element("div");
    const name = element("strong", "", message.author.name);
    name.title = message.author.id;
    body.append(name);
    if (message.text) body.append(element("p", "", message.text));
    if (message.attachment) body.append(element("p", "", "Arquivo: " + message.attachment.name));
    if (message.local_only) body.append(element("small", "", "Só neste nó"));
    item.append(avatar(message.author.name), body);
    log.append(item);
  }
  byId("chat-empty").hidden = messages.length !== 0;
  if (follow) scroller.scrollTop = scroller.scrollHeight;
}

function setNodeState(state, label) {
  byId("node-status").dataset.state = state;
  const nodeLabel = byId("node-label");
  if (nodeLabel.textContent !== label) nodeLabel.textContent = label;
}

function renderGroups(groups) {
  const list = byId("groups");
  const key = JSON.stringify(groups);
  if (key !== previousGroups) {
    previousGroups = key;
    list.replaceChildren(...groups.map(({ code, name }) => {
      const item = element("li");
      const initials = name.split(/[\s-]+/).filter(Boolean).slice(0, 2)
        .map((word) => Array.from(word)[0].toUpperCase()).join("") || "—";
      const button = element("button", "group-bubble", initials);
      button.type = "button";
      button.dataset.group = code;
      button.title = name;
      button.setAttribute("aria-label", [initials, name].join(" · "));
      button.addEventListener("click", () => void selectGroup(code));
      item.append(button);
      return item;
    }));
  }
  for (const button of list.querySelectorAll("button")) {
    if (!friendsOpen && button.dataset.group === selectedGroup) button.setAttribute("aria-current", "true");
    else button.removeAttribute("aria-current");
  }
}

function draftKey(group, channel) {
  return group + "/" + channel;
}

function showConversation(group, channel) {
  const groupChanged = selectedGroup !== group;
  if (selectedGroup) drafts.set(draftKey(selectedGroup, selectedChannel), draft.value);
  selectedGroup = group;
  selectedChannel = channel;
  renderedGroup = undefined;
  renderedChannel = undefined;
  draft.value = drafts.get(draftKey(group, channel)) ?? "";
  log.replaceChildren();
  byId("chat-empty").hidden = false;
  byId("empty-title").textContent = "Carregando conversa";
  byId("empty-copy").textContent = "";
  setChannelLabels(channel);
  const currentPeerId = liraSpaces.get(group)?.peerId || localId;
  call.setGroup(group, groupChanged ? undefined : currentPeerId, false, channel);
  if (groupChanged) {
    byId("active-group-name").textContent = "Abrindo grupo…";
    byId("room-code").textContent = "—";
    byId("group-status").textContent = "";
    byId("copy-group").textContent = "Copiar código";
    byId("members").hidden = true;
    byId("member-count").textContent = "—";
    byId("presence-empty").textContent = "Carregando presença…";
    byId("presence-empty").hidden = false;
    previousMembers = undefined;
    previousChannels = undefined;
    byId("channels").replaceChildren();
    showChannelForm(false);
  }
  setGroupControls();
  sendError = "";
  syncComposer();
}

function setChannelLabels(channel) {
  let displayName = channel;
  const client = liraSpaces.get(selectedGroup);
  if (client) {
    const ch = client.channels.find((c) => c.code === channel);
    if (ch?.name) displayName = ch.name;
  }
  byId("active-channel-name").textContent = displayName;
  byId("draft-label").textContent = "Mensagem para " + displayName;
  draft.placeholder = "Mensagem em #" + displayName;
  byId("chat-log").setAttribute("aria-label", "Mensagens em " + displayName);
}

function renderChannels(channels) {
  const list = byId("channels");
  const key = JSON.stringify(channels);
  if (key !== previousChannels) {
    previousChannels = key;
    previousCallRoster = undefined;
    const focused = document.activeElement?.dataset.channel;
    const normalized = channels.map((c) => (typeof c === "string" ? { code: c, name: c } : c));
    const ordered = [
      ...normalized.filter((c) => c.code === "geral" || c.code === "corredor"),
      ...normalized.filter((c) => c.code !== "geral" && c.code !== "corredor"),
    ];
    list.replaceChildren(...ordered.map(({ code, name }) => {
      const item = element("li");
      const link = element("a", "channel");
      link.href = "#chat";
      link.dataset.channel = code;
      const marker = element("span", "", "#");
      marker.setAttribute("aria-hidden", "true");
      link.append(marker, document.createTextNode(name || code));
      link.addEventListener("click", (event) => {
        event.preventDefault();
        if (selectedChannel !== code) {
          const client = liraSpaces.get(selectedGroup);
          if (client) {
            client.setChannel(code);
          } else {
            showConversation(selectedGroup, code);
          }
          void refresh();
        }
        if (panelToggle.offsetWidth) {
          panelToggle.setAttribute("aria-expanded", "false");
          byId("chat").focus();
        }
      });
      const roster = element("ul", "channel-call");
      roster.dataset.callChannel = code;
      roster.setAttribute("aria-label", "Em chamada em #" + code);
      roster.hidden = true;
      item.append(link, roster);
      if (focused === code) requestAnimationFrame(() => link.isConnected && link.focus());
      return item;
    }));
  }
  for (const link of list.querySelectorAll("a")) {
    if (link.dataset.channel === selectedChannel) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
}

function renderCallRoster(members) {
  const key = JSON.stringify(members);
  if (key === previousCallRoster) return;
  previousCallRoster = key;
  const byChannel = new Map();
  for (const member of members) {
    if (!byChannel.has(member.channel)) byChannel.set(member.channel, []);
    byChannel.get(member.channel).push(member);
  }
  for (const roster of byId("channels").querySelectorAll("[data-call-channel]")) {
    const participants = byChannel.get(roster.dataset.callChannel) ?? [];
    roster.replaceChildren(...participants.map(({ name }) => {
      const item = element("li", "channel-call-member");
      item.append(avatar(name), element("span", "", name));
      return item;
    }));
    roster.hidden = participants.length === 0;
  }
}

function showChannelForm(open) {
  channelForm.hidden = !open;
  createChannel.setAttribute("aria-expanded", String(open));
  byId("channel-error").textContent = "";
  if (open) channelInput.focus();
  else channelForm.reset();
}

createChannel.addEventListener("click", () => showChannelForm(channelForm.hidden));
channelForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (savingChannel || !renderedGroup) return;
  const channel = channelInput.value.trim().normalize("NFD").replace(/\p{Mark}/gu, "")
    .toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
  if (!channel) {
    byId("channel-error").textContent = "Digite um nome para o canal.";
    return;
  }
  const group = renderedGroup;
  savingChannel = true;
  byId("save-channel").disabled = true;
  byId("channel-error").textContent = "";
  try {
    await post("/api/channels", { group, channel }, "Não foi possível criar o canal.");
    if (selectedGroup !== group) return;
    showChannelForm(false);
    showConversation(group, channel);
    panelToggle.setAttribute("aria-expanded", "false");
    await refresh();
    if (selectedGroup === group && selectedChannel === channel) draft.focus();
  } catch (error) {
    if (selectedGroup === group) byId("channel-error").textContent = error.message;
  } finally {
    savingChannel = false;
    byId("save-channel").disabled = false;
  }
});

async function selectGroup(code) {
  if (!friendsOpen && code === selectedGroup) return;
  const isLira = liraSpaces.has(code);
  const client = isLira ? liraSpaces.get(code) : null;
  call.setLiraClient(client);

  const returning = friendsOpen;
  const previousGroup = selectedGroup;
  const previousChannel = selectedChannel;
  if (returning) {
    saveDraft();
    currentRefresh = undefined;
    friendsOpen = false;
    currentFriend = undefined;
    selectedGroup = undefined;
    delete workspace.dataset.view;
    home.removeAttribute("aria-current");
    byId("group-panel").setAttribute("aria-label", "Painel do grupo");
    panelToggle.setAttribute("aria-label", "Painel do grupo");
    panelToggle.title = "Painel do grupo";
    byId("friends-panel").hidden = true;
    byId("friends-panel").previousElementSibling.hidden = false;
    byId("conversation-marker").textContent = "#";
    byId("friend-bio").hidden = true;
  }
  const defaultChannel = isLira ? (client.selectedChannelCode || "corredor") : "geral";
  showConversation(code, returning && previousGroup === code ? previousChannel : defaultChannel);
  await refresh();
}

function setGroupControls() {
  byId("create-group").disabled = !online;
  byId("join-group").disabled = !online;
  byId("copy-group").disabled = !online || !renderedGroup;
  createChannel.disabled = !online || !renderedGroup;
}

function openGroupDialog(create) {
  creatingGroup = create;
  autoCode = true;
  byId("group-form").reset();
  groupError.textContent = "";
  byId("group-name-field").hidden = !create;
  groupName.required = create;
  const action = create ? "Criar grupo" : "Entrar no grupo";
  byId("group-dialog-title").textContent = action;
  saveGroup.textContent = action;
  groupDialog.showModal();
  (create ? groupName : groupCode).focus();
}

byId("create-group").addEventListener("click", () => openGroupDialog(true));
byId("join-group").addEventListener("click", () => openGroupDialog(false));
byId("cancel-group").addEventListener("click", () => groupDialog.close());
groupDialog.addEventListener("cancel", (event) => {
  if (savingGroup) event.preventDefault();
});
groupCode.addEventListener("input", () => { autoCode = groupCode.value === ""; });
groupName.addEventListener("input", () => {
  if (!autoCode) return;
  groupCode.value = groupName.value.normalize("NFD").replace(/\p{Mark}/gu, "")
    .toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 32);
});

async function post(url, body, fallback) {
  const response = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(5000),
  });
  if (!response.ok) {
    const problem = await response.json().catch(() => null);
    throw new Error(problem?.error ?? fallback);
  }
}

byId("group-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (savingGroup) return;
  const rawInput = groupCode.value.trim();
  const invite = parseLiraInvite(rawInput);
  if (invite) {
    groupError.textContent = "";
    savingGroup = true;
    saveGroup.disabled = true;
    byId("cancel-group").disabled = true;
    try {
      const spaceGroupCode = "lira:" + invite.room.toLowerCase();
      joinLiraSpace(invite, spaceGroupCode);
      groupDialog.close();
      await selectGroup(spaceGroupCode);
      byId("groups").querySelector(`[data-group="${spaceGroupCode}"]`)?.focus();
      return;
    } catch (error) {
      groupError.textContent = error.message || "Não foi possível entrar no espaço Lira.";
      return;
    } finally {
      savingGroup = false;
      saveGroup.disabled = false;
      byId("cancel-group").disabled = false;
    }
  }

  const code = rawInput;
  const body = { code, name: creatingGroup ? groupName.value : null };
  groupError.textContent = "";
  savingGroup = true;
  saveGroup.disabled = true;
  byId("cancel-group").disabled = true;
  try {
    await post("/api/groups", body, "Não foi possível abrir o grupo.");
    groupDialog.close();
    await selectGroup(code);
    byId("groups").querySelector('[aria-current="true"]')?.focus();
  } catch (error) {
    groupError.textContent = error instanceof TypeError || error.name === "TimeoutError"
      ? "Não foi possível acessar o nó local."
      : error.message;
  } finally {
    savingGroup = false;
    saveGroup.disabled = false;
    byId("cancel-group").disabled = false;
  }
});

byId("copy-group").addEventListener("click", async () => {
  const code = renderedGroup;
  if (!code) return;
  const isLira = liraSpaces.has(code);
  const client = isLira ? liraSpaces.get(code) : null;
  const copyText = client?.invite?.rawInvite || code;
  let status;
  try {
    await navigator.clipboard.writeText(copyText);
    status = isLira ? "Link copiado." : "Código copiado.";
  } catch {
    status = isLira ? "Selecione e copie o link acima." : "Selecione e copie o código em Código público.";
  }
  if (renderedGroup !== code) return;
  byId("group-status").textContent = status;
  if (status.includes("copiado")) byId("copy-group").textContent = "Copiado";
});

function renderSnapshot(snapshot) {
  online = true;
  setNodeState("online", "Nó local ativo");
  if (selectedGroup !== snapshot.room || selectedChannel !== snapshot.channel) {
    showConversation(snapshot.room, snapshot.channel);
  }
  renderedGroup = snapshot.room;
  renderedChannel = snapshot.channel;
  call.setGroup(snapshot.room, snapshot.local.id, true, snapshot.channel);
  localGroupsCache = snapshot.groups;
  renderGroups(getCombinedGroups(snapshot.groups));
  renderChannels(snapshot.channels);
  renderCallRoster(snapshot.call_members);
  byId("active-group-name").textContent = snapshot.groups.find(({ code }) => code === snapshot.room).name;
  byId("room-code").textContent = snapshot.room;
  setGroupControls();
  if (localId !== snapshot.local.id) log.replaceChildren();
  localId = snapshot.local.id;
  setProfileName(snapshot.local.name);
  byId("empty-title").textContent = "Ainda sem mensagens";
  byId("empty-copy").textContent = "Dê um oi para começar a conversa.";
  renderMembers(snapshot.local, snapshot.members);
  renderAddresses(snapshot.addresses, snapshot.discovery);
  renderMessages(snapshot.messages);
  syncComposer();
}

function renderOffline() {
  online = false;
  if (friendsOpen) {
    currentFriend = undefined;
    call.setGroup(selectedFriend ? "dm/" + selectedFriend : undefined, localId, false);
    friendsStatus.textContent = "Nó local indisponível.";
  } else call.setGroup(selectedGroup, localId, false, selectedChannel);
  renderCallRoster([]);
  setGroupControls();
  previousMembers = undefined;
  setNodeState("offline", "Nó local indisponível");
  byId("presence-empty").hidden = false;
  byId("presence-empty").textContent = "Aguardando a reconexão com o nó local.";
  byId("member-count").textContent = "—";
  byId("members").hidden = true;
  byId("empty-title").textContent = "Nó local indisponível";
  byId("empty-copy").textContent = "Inicie o Lira Clean para abrir a conversa.";
  syncComposer();
}

function refresh() {
  const inFriends = friendsOpen;
  const peer = inFriends ? selectedFriend : undefined;
  const code = selectedGroup;
  const channel = selectedChannel;
  const key = JSON.stringify([inFriends, peer, code, channel]);
  if (currentRefresh?.key === key) return currentRefresh.promise;
  const request = { key };
  currentRefresh = request;
  request.promise = (async () => {
    try {
      const socialUrl = peer ? "/api/social?" + new URLSearchParams({ peer }) : "/api/social";
      const get = async (url) => {
        const response = await fetch(url, { signal: AbortSignal.timeout(3000) });
        if (!response.ok) throw new Error("Falha ao consultar o nó.");
        return response.json();
      };
      if (inFriends) {
        const view = await get(socialUrl);
        if (currentRefresh === request) renderSocial(view, true);
      } else if (liraSpaces.has(code)) {
        const client = liraSpaces.get(code);
        const [localSnapshot, view] = await Promise.all([
          get("/api/room").catch(() => null),
          get(socialUrl).catch(() => undefined),
        ]);
        if (currentRefresh === request) {
          if (localSnapshot) {
            localGroupsCache = localSnapshot.groups;
            localId = localSnapshot.local.id;
            setProfileName(localSnapshot.local.name);
          }
          renderLiraSpaceSnapshot(client);
          if (view) renderSocial(view, false);
        }
      } else {
        const query = new URLSearchParams({ channel });
        if (code) query.set("group", code);
        const [snapshot, view] = await Promise.all([get("/api/room?" + query), get(socialUrl).catch(() => undefined)]);
        if (currentRefresh === request) {
          localGroupsCache = snapshot.groups;
          renderSnapshot(snapshot);
          if (view) renderSocial(view, false);
        }
      }
    } catch {
      if (currentRefresh === request) renderOffline();
    } finally {
      if (currentRefresh === request) currentRefresh = undefined;
    }
  })();
  return request.promise;
}

async function poll() {
  if (!document.hidden) await refresh();
  setTimeout(poll, 1000);
}

let sendError = "";
function syncComposer() {
  const length = Array.from(draft.value.trim()).length;
  const tooLong = length > maxMessage;
  const canCompose = friendsOpen ? Boolean(currentFriend) : Boolean(renderedGroup);
  const canSend = friendsOpen ? currentFriend?.online : canCompose;
  byId("composer").hidden = friendsOpen && !selectedFriend;
  byId("call-bar").hidden = friendsOpen && !selectedFriend;
  draft.disabled = !canCompose;
  draft.readOnly = sending;
  send.disabled = !online || !canSend || sending || length === 0 || tooLong;
  byId("draft-count").textContent = `${length}/${maxMessage}`;
  const status = byId("compose-status");
  const hint = tooLong ? "Limite de 500 caracteres." : sendError || (currentFriend && !currentFriend.online ? "Seu amigo está offline." : "");
  status.dataset.error = String(Boolean(hint) || !online);
  const label = sending ? "Enviando…" : !canCompose && online ? "Abrindo conversa…" : hint || (online ? "Enter para enviar" : "Nó indisponível");
  if (status.textContent !== label) status.textContent = label;
}

draft.addEventListener("input", () => {
  sendError = "";
  syncComposer();
});
byId("composer").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (send.disabled) return;
  const group = renderedGroup;
  const channel = renderedChannel;
  const peer = friendsOpen ? currentFriend?.id : undefined;
  const key = conversationKey();
  const text = draft.value.trim();
  sending = true;
  sendError = "";
  syncComposer();
  try {
    if (peer) {
      let entry = privateMessageIds.get(peer);
      if (entry?.text !== text) {
        entry = { text, id: crypto.randomUUID().replaceAll("-", "") };
        privateMessageIds.set(peer, entry);
      }
      await post("/api/social", { action: "message", peer, text, id: entry.id }, "A mensagem não foi enviada.");
      privateMessageIds.delete(peer);
    } else if (liraSpaces.has(group)) {
      const client = liraSpaces.get(group);
      client.sendMessage(text);
    } else await post("/api/messages", { group, channel, text }, "A mensagem não foi enviada.");
    drafts.delete(key);
    if (conversationKey() === key) {
      draft.value = "";
      draft.focus();
    }
    await refresh();
  } catch (error) {
    if (conversationKey() === key) {
      sendError = error instanceof TypeError || error.name === "TimeoutError"
        ? "Não foi possível confirmar o envio."
        : error.message;
    }
  } finally {
    sending = false;
    syncComposer();
  }
});

document.addEventListener("visibilitychange", () => {
  if (!document.hidden) void refresh();
});
restoreLiraSpaces();
void poll();
