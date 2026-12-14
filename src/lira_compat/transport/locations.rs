//! Só metadados de voz. Mapas grandes podem não caber no canal JSON do PeerJS.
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

pub(super) fn from_map(map: &Value) -> Vec<VoiceArea> {
    let mut areas = Vec::new();
    let furniture = map["furniture"].as_array().into_iter().flatten();
    let mut houses = std::collections::BTreeMap::new();
    for item in furniture {
        if let Some(id) = text(&item["id"])
            && (text(&item["houseName"]).is_some() || text(&item["houseOwnerId"]).is_some())
        {
            houses.insert(id, text(&item["houseName"]));
        }
    }
    if let Some(interiors) = map["houseInteriors"].as_object() {
        for (id, interior) in interiors {
            if !id.is_empty() && id.len() <= 512 {
                houses
                    .entry(id.as_str())
                    .or_insert(None)
                    .get_or_insert(text(&interior["name"]).unwrap_or("Casa"));
            }
        }
    }
    for zone in map["zones"].as_array().into_iter().flatten() {
        let Some(id) = text(&zone["id"]) else {
            continue;
        };
        if let Some(house) = id.strip_prefix(HOUSE) {
            houses.entry(house).or_insert(text(&zone["name"]));
        } else if zone["isLocked"] != true && areas.len() < MAX_AREAS {
            areas.push(VoiceArea::new(
                Some(id),
                None,
                text(&zone["name"]).unwrap_or("Sala"),
            ));
        }
    }
    for (id, name) in houses {
        if areas.len() >= MAX_AREAS {
            break;
        }
        let base = format!("{HOUSE}{id}");
        let name = name.unwrap_or("Casa");
        areas.push(VoiceArea::new(Some(&base), Some(id), name));
        for zone in map["houseInteriors"][id]["zones"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(room) = text(&zone["id"])
                && room != base
                && zone["isLocked"] != true
                && areas.len() < MAX_AREAS
            {
                let room_name = text(&zone["name"]).unwrap_or("Sala");
                areas.push(VoiceArea::new(
                    Some(room),
                    Some(id),
                    &format!("{name} · {room_name}"),
                ));
            }
        }
    }
    areas
}

impl GuestState {
    fn voice_areas(&self) -> Vec<VoiceArea> {
        let mut areas = vec![VoiceArea::new(None, None, "Corredor Geral")];
        areas.extend(self.map_areas.iter().cloned());
        // Sem o mapa, mantenha a seleção mesmo se o último visitante sair.
        for pos in
            std::iter::once(&self.local_position).chain(self.roster.values().map(|p| &p.position))
        {
            if areas.len() > MAX_AREAS || areas.iter().any(|a| a.matches(pos)) {
                continue;
            }
            if let (Some(house), Some(zone)) = (&pos.house_id, &pos.zone_id) {
                if self
                    .map_areas
                    .iter()
                    .any(|a| a.house_id.as_ref() == Some(house))
                {
                    continue;
                }
                let label = if zone == &format!("{HOUSE}{house}") {
                    format!("Casa {house}")
                } else {
                    format!("Casa {house} · {zone}")
                };
                areas.push(VoiceArea::new(Some(zone), Some(house), &label));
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
        self.local_position = position;
        self.media_attempts.clear();
        self.reconcile_media().await;
        self.publish_voice_areas().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lira_compat::media::call_eligible;

    #[test]
    fn house_uses_furniture_id_and_keeps_rooms_separate() {
        let areas = from_map(&json!({
            "zones": [{"id":"kitchen","name":"Cozinha"}, {"id":"house-zone-a","name":"Casa"}],
            "furniture": [{"id":"a","houseName":"Azul"}, {"id":"chair"}],
            "houseInteriors": {
                "a":{"name":"Casa","zones":[{"id":"studio","name":"Estúdio"},{"id":"locked","isLocked":true}]},
                "b":{"name":"Verde","zones":[{"id":"studio","name":"Estúdio"}]}
            }
        }));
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
}
