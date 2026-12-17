//! Catálogo leve de áreas de voz (zonas, casas e cômodos) extraído do mapa.
use std::collections::BTreeMap;

use super::{GuestEvent, GuestState, PlayerPosition, network_message, now_ms};
use serde_json::{Value, json};

const HOUSE: &str = "house-zone-";
const MAX_AREAS: usize = 128;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct VoiceArea {
    pub zone_id: Option<String>,
    pub house_id: Option<String>,
    pub name: String,
    pub selected: bool,
    pub occupants: Vec<String>,
}

impl VoiceArea {
    fn new(zone: Option<&str>, house: Option<&str>, name: &str) -> Self {
        Self {
            zone_id: zone.map(str::to_owned),
            house_id: house.map(str::to_owned),
            name: name.chars().take(96).collect(),
            selected: false,
            occupants: Vec::new(),
        }
    }

    fn matches(&self, position: &PlayerPosition) -> bool {
        self.zone_id == position.zone_id && self.house_id == position.house_id
    }
}

#[derive(Debug, Clone)]
struct ZoneEntry {
    id: String,
    name: String,
    is_locked: bool,
}

#[derive(Debug, Clone, Default)]
struct HouseEntry {
    name: Option<String>,
    zones: Vec<ZoneEntry>,
}

/// Estado enxuto das zonas e casas sincronizadas via `MAP_SYNC`, `MAP_EDIT` e
/// `ROOM_LOCK_TOGGLE`, sem manter grades de pisos/paredes nem assets.
#[derive(Debug, Clone, Default)]
pub(super) struct MapVoiceCatalog {
    zones: Vec<ZoneEntry>,
    houses: BTreeMap<String, HouseEntry>,
}

fn upsert_zone(list: &mut Vec<ZoneEntry>, id: &str, name: &str, is_locked: bool) {
    if let Some(existing) = list.iter_mut().find(|z| z.id == id) {
        existing.name = name.to_owned();
        existing.is_locked = is_locked;
    } else if list.len() < MAX_AREAS * 2 {
        list.push(ZoneEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            is_locked,
        });
    }
}

impl MapVoiceCatalog {
    pub(super) fn from_map(map: &Value) -> Self {
        let mut catalog = Self::default();
        let furniture = map["furniture"].as_array().into_iter().flatten();
        for item in furniture {
            if let Some(id) = text(&item["id"])
                && (text(&item["houseName"]).is_some() || text(&item["houseOwnerId"]).is_some())
            {
                catalog.houses.entry(id.to_owned()).or_default().name =
                    text(&item["houseName"]).map(str::to_owned);
            }
        }
        if let Some(interiors) = map["houseInteriors"].as_object() {
            for (id, interior) in interiors {
                if id.is_empty() || id.len() > 512 {
                    continue;
                }
                let entry = catalog.houses.entry(id.clone()).or_default();
                if entry.name.is_none() {
                    entry.name = Some(text(&interior["name"]).unwrap_or("Casa").to_owned());
                }
                let base = format!("{HOUSE}{id}");
                for zone in interior["zones"].as_array().into_iter().flatten() {
                    if let Some(room) = text(&zone["id"])
                        && room != base
                    {
                        upsert_zone(
                            &mut entry.zones,
                            room,
                            text(&zone["name"]).unwrap_or("Sala"),
                            zone["isLocked"] == true,
                        );
                    }
                }
            }
        }
        for zone in map["zones"].as_array().into_iter().flatten() {
            let Some(id) = text(&zone["id"]) else {
                continue;
            };
            if let Some(house) = id.strip_prefix(HOUSE) {
                let entry = catalog.houses.entry(house.to_owned()).or_default();
                if entry.name.is_none() {
                    entry.name = text(&zone["name"]).map(str::to_owned);
                }
            } else {
                upsert_zone(
                    &mut catalog.zones,
                    id,
                    text(&zone["name"]).unwrap_or("Sala"),
                    zone["isLocked"] == true,
                );
            }
        }
        catalog
    }

    pub(super) fn to_areas(&self) -> Vec<VoiceArea> {
        let mut areas = Vec::new();
        for zone in &self.zones {
            if !zone.is_locked && areas.len() < MAX_AREAS {
                areas.push(VoiceArea::new(Some(&zone.id), None, &zone.name));
            }
        }
        for (id, house) in &self.houses {
            if areas.len() >= MAX_AREAS {
                break;
            }
            let base = format!("{HOUSE}{id}");
            let name = house.name.as_deref().unwrap_or("Casa");
            areas.push(VoiceArea::new(Some(&base), Some(id), name));
            for zone in &house.zones {
                if !zone.is_locked && areas.len() < MAX_AREAS {
                    areas.push(VoiceArea::new(
                        Some(&zone.id),
                        Some(id),
                        &format!("{name} · {}", zone.name),
                    ));
                }
            }
        }
        areas
    }

    pub(super) fn has_house(&self, house_id: &str) -> bool {
        self.houses.contains_key(house_id)
    }

    pub(super) fn has_zone(&self, zone_id: &str) -> bool {
        self.zones.iter().any(|z| z.id == zone_id)
    }

    /// Aplica edições incrementais (`MAP_EDIT`) enviadas pelo host em tempo real.
    pub(super) fn apply_map_edit(&mut self, payload: &Value) -> bool {
        let Some(action) = payload.get("action").and_then(Value::as_str) else {
            return false;
        };
        let Some(data) = payload.get("data").filter(|d| d.is_object()) else {
            return false;
        };
        let house_id = data.get("houseId").and_then(text);
        match action {
            "add_zone" => {
                let zone = &data["zone"];
                let Some(id) = text(&zone["id"]) else {
                    return false;
                };
                let name = text(&zone["name"]).unwrap_or("Sala");
                let is_locked = zone["isLocked"] == true;
                if let Some(hid) = house_id {
                    if id == format!("{HOUSE}{hid}") {
                        return false;
                    }
                    let entry = self.houses.entry(hid.to_owned()).or_default();
                    upsert_zone(&mut entry.zones, id, name, is_locked);
                } else if let Some(hid) = id.strip_prefix(HOUSE) {
                    let entry = self.houses.entry(hid.to_owned()).or_default();
                    if entry.name.is_none() {
                        entry.name = Some(name.to_owned());
                    }
                } else {
                    upsert_zone(&mut self.zones, id, name, is_locked);
                }
                true
            }
            "update_zone" => {
                let Some(id) = text(&data["id"]) else {
                    return false;
                };
                let patch = data
                    .get("partial")
                    .or_else(|| data.get("zone"))
                    .filter(|v| v.is_object());
                let Some(patch) = patch else {
                    return false;
                };
                let list = match house_id {
                    Some(hid) => match self.houses.get_mut(hid) {
                        Some(house) => &mut house.zones,
                        None => return false,
                    },
                    None => &mut self.zones,
                };
                let Some(zone) = list.iter_mut().find(|z| z.id == id) else {
                    return false;
                };
                if let Some(name) = text(&patch["name"]) {
                    zone.name = name.to_owned();
                }
                if let Some(locked) = patch.get("isLocked").and_then(Value::as_bool) {
                    zone.is_locked = locked;
                }
                true
            }
            "remove_zone" => {
                let Some(id) = text(&data["id"]) else {
                    return false;
                };
                let list = match house_id {
                    Some(hid) => match self.houses.get_mut(hid) {
                        Some(house) => &mut house.zones,
                        None => return false,
                    },
                    None => &mut self.zones,
                };
                let before = list.len();
                list.retain(|z| z.id != id);
                list.len() != before
            }
            "add_furniture" if house_id.is_none() => {
                let furn = &data["furniture"];
                let Some(id) = text(&furn["id"]) else {
                    return false;
                };
                if text(&furn["houseName"]).is_some() || text(&furn["houseOwnerId"]).is_some() {
                    let entry = self.houses.entry(id.to_owned()).or_default();
                    if let Some(name) = text(&furn["houseName"]) {
                        entry.name = Some(name.to_owned());
                    }
                    return true;
                }
                false
            }
            "remove_furniture" if house_id.is_none() => {
                let Some(id) = text(&data["id"]) else {
                    return false;
                };
                self.houses.remove(id).is_some()
            }
            _ => false,
        }
    }

    pub(super) fn apply_room_lock_toggle(&mut self, payload: &Value) -> bool {
        let Some(zone_id) = text(&payload["zoneId"]) else {
            return false;
        };
        let Some(is_locked) = payload.get("isLocked").and_then(Value::as_bool) else {
            return false;
        };
        let house_id = payload.get("houseId").and_then(text);
        let list = match house_id {
            Some(hid) => match self.houses.get_mut(hid) {
                Some(house) => &mut house.zones,
                None => return false,
            },
            None => &mut self.zones,
        };
        let Some(zone) = list.iter_mut().find(|z| z.id == zone_id) else {
            return false;
        };
        if zone.is_locked == is_locked {
            return false;
        }
        zone.is_locked = is_locked;
        true
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty() && s.len() <= 512)
}

pub(super) fn player_position(player: &Value, previous: Option<&PlayerPosition>) -> PlayerPosition {
    // PLAYER_UPDATE é parcial. null explícito significa que a pessoa saiu.
    let mut pos = previous.cloned().unwrap_or(PlayerPosition {
        x: 0.0,
        y: 0.0,
        ..Default::default()
    });
    pos.x = player["x"].as_f64().unwrap_or(pos.x);
    pos.y = player["y"].as_f64().unwrap_or(pos.y);
    if let Some(zone) = player.get("currentZoneId") {
        pos.zone_id = text(zone).map(str::to_owned);
    }
    if let Some(house) = player.get("currentHouseId") {
        let old_house = pos.house_id.take();
        pos.house_id = text(house).map(str::to_owned);
        if old_house != pos.house_id && player.get("currentZoneId").is_none() {
            pos.zone_id = pos.house_id.as_ref().map(|id| format!("{HOUSE}{id}"));
        }
    } else if let Some(id) = pos.zone_id.as_deref().and_then(|z| z.strip_prefix(HOUSE)) {
        pos.house_id = Some(id.to_owned());
    }
    pos
}

impl GuestState {
    fn voice_areas(&self) -> Vec<VoiceArea> {
        let mut areas = vec![VoiceArea::new(None, None, "Corredor Geral")];
        areas.extend(self.map_catalog.to_areas());
        // Sem o mapa (ou antes do MAP_SYNC), mantenha a seleção e áreas ocupadas.
        for pos in
            std::iter::once(&self.local_position).chain(self.roster.values().map(|p| &p.position))
        {
            if areas.len() > MAX_AREAS || areas.iter().any(|a| a.matches(pos)) {
                continue;
            }
            if let (Some(house), Some(zone)) = (&pos.house_id, &pos.zone_id) {
                if self.map_catalog.has_house(house) {
                    continue;
                }
                let label = if zone == &format!("{HOUSE}{house}") {
                    format!("Casa {house}")
                } else {
                    format!("Casa {house} · {zone}")
                };
                areas.push(VoiceArea::new(Some(zone), Some(house), &label));
            } else if pos.house_id.is_none()
                && let Some(zone) = &pos.zone_id
            {
                if self.map_catalog.has_zone(zone) {
                    continue;
                }
                areas.push(VoiceArea::new(Some(zone), None, &format!("Zona {zone}")));
            }
        }
        for area in &mut areas {
            area.selected = area.matches(&self.local_position);
            area.occupants = self
                .roster
                .values()
                .filter(|p| area.matches(&p.position))
                .map(|p| p.name.clone())
                .collect();
        }
        areas
    }

    pub(super) async fn publish_voice_areas(&self) {
        let _ = self
            .events
            .send(GuestEvent::VoiceAreas(self.voice_areas()))
            .await;
    }

    pub(super) async fn select_voice_area(
        &mut self,
        zone_id: Option<String>,
        house_id: Option<String>,
    ) {
        let Some(area) = self
            .voice_areas()
            .into_iter()
            .find(|area| area.zone_id == zone_id && area.house_id == house_id && !area.selected)
        else {
            return;
        };
        let mut position = self
            .roster
            .values()
            .filter(|p| area.matches(&p.position))
            .max_by_key(|p| p.is_host)
            .map(|p| p.position.clone())
            .unwrap_or_default();
        position.zone_id = zone_id;
        position.house_id = house_id;
        let update = network_message(
            "PLAYER_UPDATE",
            &self.peer_id,
            json!({"player": {
                "id": self.peer_id, "x": position.x, "y": position.y, "isMoving": false,
                "currentZoneId": position.zone_id, "currentHouseId": position.house_id,
            }}),
            now_ms(),
        );
        if self.send_dc(&update).await.is_err() {
            let _ = self
                .events
                .send(GuestEvent::System(
                    "Não foi possível trocar a área de voz.".into(),
                ))
                .await;
            return;
        }
        let old_zone = self.local_position.zone_id.clone();
        self.local_position = position;
        if let Some(prev_zone) =
            old_zone.filter(|prev| Some(prev.as_str()) != self.local_position.zone_id.as_deref())
        {
            let scope = format!("zone:{prev_zone}");
            let _ = self.sender_keys.rotate_scope(&scope);
            self.sender_keys.clear_scope_inbound(&scope);
        }
        self.media_attempts.clear();
        self.reconcile_media().await;
        self.publish_voice_areas().await;
        self.flush_pending_group().await;
    }

    /// Teleporta o convidado para a posição exata (`x`, `y`, zona e casa) de
    /// outro participante no roster, permitindo entrar na mesma chamada de voz
    /// mesmo quando ambos estão no corredor geral.
    pub(super) async fn teleport_to_peer(&mut self, peer_id: &str) {
        let Some(target) = self.roster.get(peer_id) else {
            return;
        };
        let position = target.position.clone();
        let update = network_message(
            "PLAYER_UPDATE",
            &self.peer_id,
            json!({"player": {
                "id": self.peer_id, "x": position.x, "y": position.y, "isMoving": false,
                "currentZoneId": position.zone_id, "currentHouseId": position.house_id,
            }}),
            now_ms(),
        );
        if self.send_dc(&update).await.is_err() {
            let _ = self
                .events
                .send(GuestEvent::System(
                    "Não foi possível teleportar até o participante.".into(),
                ))
                .await;
            return;
        }
        let old_zone = self.local_position.zone_id.clone();
        self.local_position = position;
        if let Some(prev_zone) =
            old_zone.filter(|prev| Some(prev.as_str()) != self.local_position.zone_id.as_deref())
        {
            let scope = format!("zone:{prev_zone}");
            let _ = self.sender_keys.rotate_scope(&scope);
            self.sender_keys.clear_scope_inbound(&scope);
        }
        self.media_attempts.clear();
        self.reconcile_media().await;
        self.publish_voice_areas().await;
        self.flush_pending_group().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lira_compat::media::call_eligible;

    #[test]
    fn house_uses_furniture_id_and_keeps_rooms_separate() {
        let catalog = MapVoiceCatalog::from_map(&json!({
            "zones": [{"id":"kitchen","name":"Cozinha"}, {"id":"house-zone-a","name":"Casa"}],
            "furniture": [{"id":"a","houseName":"Azul"}, {"id":"chair"}],
            "houseInteriors": {
                "a":{"name":"Casa","zones":[{"id":"studio","name":"Estúdio"},{"id":"locked","isLocked":true}]},
                "b":{"name":"Verde","zones":[{"id":"studio","name":"Estúdio"}]}
            }
        }));
        let areas = catalog.to_areas();
        assert_eq!(areas.len(), 5);
        let house = player_position(
            &json!({"currentHouseId":"a","currentZoneId":"house-zone-a"}),
            None,
        );
        assert!(areas.iter().any(|a| a.name == "Azul" && a.matches(&house)));
        let studio = player_position(&json!({"currentZoneId":"studio"}), Some(&house));
        assert!(
            areas
                .iter()
                .any(|a| a.name == "Azul · Estúdio" && a.matches(&studio))
        );
        let other = player_position(
            &json!({"currentHouseId":"b","currentZoneId":"studio"}),
            None,
        );
        assert!(!call_eligible(&studio, &other, false));
        let muted = player_position(&json!({"isMuted":true}), Some(&studio));
        assert_eq!(muted, studio);
        let left = player_position(
            &json!({"currentZoneId":null,"currentHouseId":null}),
            Some(&studio),
        );
        assert_eq!((left.zone_id, left.house_id), (None, None));
    }

    #[test]
    fn map_edit_and_lock_toggle_update_voice_catalog_live() {
        let mut catalog = MapVoiceCatalog::from_map(&json!({
            "zones": [{"id":"z1","name":"Nova Sala Privada","isLocked":false}],
            "furniture": [],
            "houseInteriors": {}
        }));
        assert_eq!(catalog.to_areas().len(), 1);
        assert_eq!(catalog.to_areas()[0].name, "Nova Sala Privada");

        // Adiciona nova zona e renomeia
        assert!(catalog.apply_map_edit(&json!({
            "action": "add_zone",
            "data": { "zone": { "id": "z2", "name": "Reunião", "isLocked": false } }
        })));
        assert_eq!(catalog.to_areas().len(), 2);

        assert!(catalog.apply_map_edit(&json!({
            "action": "update_zone",
            "data": { "id": "z2", "partial": { "name": "Daily" } }
        })));
        assert!(catalog.to_areas().iter().any(|a| a.name == "Daily"));

        // Tranca e destranca via ROOM_LOCK_TOGGLE preservando o nome
        assert!(catalog.apply_room_lock_toggle(&json!({
            "zoneId": "z2", "isLocked": true
        })));
        assert_eq!(catalog.to_areas().len(), 1);
        assert!(catalog.has_zone("z2"));

        assert!(catalog.apply_room_lock_toggle(&json!({
            "zoneId": "z2", "isLocked": false
        })));
        assert!(catalog.to_areas().iter().any(|a| a.name == "Daily"));

        // Remove zona
        assert!(catalog.apply_map_edit(&json!({
            "action": "remove_zone",
            "data": { "id": "z2" }
        })));
        assert_eq!(catalog.to_areas().len(), 1);
    }
}
