use crate::Core;
use eframe::egui;
use lira_clean::{
    internet::directory::{self, Config, Source, View},
    room::Command,
};
use std::time::{Duration, Instant};

pub struct Panel {
    open: bool,
    config: Config,
    endpoint: String,
    view: Option<View>,
    notice: String,
    refresh: Instant,
}
impl Default for Panel {
    fn default() -> Self {
        Self {
            open: false,
            config: Config::default(),
            endpoint: String::new(),
            view: None,
            notice: String::new(),
            refresh: Instant::now(),
        }
    }
}
impl Panel {
    pub fn open(&mut self, core: &Core) {
        self.open = true;
        self.notice.clear();
        match core.ask(Command::DirectoryView) {
            Ok(view) => {
                self.config = view.config.clone();
                self.view = Some(view);
            }
            Err(error) => self.notice = error,
        }
        self.refresh = Instant::now();
    }
    pub fn show(&mut self, ctx: &egui::Context, core: &Core) {
        if !self.open {
            return;
        }
        if Instant::now() >= self.refresh {
            if let Ok(view) = core.ask(Command::DirectoryView) {
                self.view = Some(view);
            }
            self.refresh = Instant::now() + Duration::from_millis(750);
        }
        let mut open = self.open;
        let mut close = false;
        egui::Window::new("Rede P2P e catálogos").open(&mut open).default_width(590.0).resizable(true).show(ctx,|ui| {
            ui.heading("Fontes de descoberta");
            if let Some(view)=&self.view {
                ui.label(format!("Nós no catálogo local: {}",view.nodes.len()));
                ui.label(if view.offering {"Relay público anunciado"} else if view.config.offer_relay {"Relay público aguardando acesso externo"} else {"Relay público desativado"});
            }
            ui.label("O serviço de sinalização (code.run) é uma fonte inicial. O cache local e os convites também ajudam a encontrar os participantes.");
            ui.small("A sincronização é automática quando o catálogo muda.");
            let mut remove=None;
            egui::ScrollArea::vertical().id_salt("catalog-sources").max_height(220.0).show(ui,|ui| {
                for (index,source) in self.config.sources.iter_mut().enumerate() {
                    ui.push_id(index,|ui| {ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut source.enabled,format!("Ativar catálogo {}",index+1));
                            if ui.button(format!("Remover catálogo {}",index+1)).clicked(){remove=Some(index);}
                        });
                        let name=format!("Endpoint do catálogo {}",index+1);
                        ui.label(&name);
                        crate::context::edit(ui,&name,&mut source.url,false,|editor|editor.desired_width(f32::INFINITY));
                    });});
                }
            });
            if let Some(index)=remove {self.config.sources.remove(index);}
            ui.push_id("catalog-editor",|ui| {
                ui.label("Novo endpoint de catálogo");
                crate::context::edit(ui,"Novo endpoint de catálogo",&mut self.endpoint,false,|editor|editor.hint_text("https://servidor/p2p/catalog/v1").desired_width(f32::INFINITY));
                if ui.add_enabled(self.config.sources.len()<directory::MAX_SOURCES,egui::Button::new("Adicionar catálogo")).clicked() {
                    match directory::source_url(&self.endpoint,true) {
                        Ok(url)=>{
                            if !self.config.sources.iter().any(|source|source.url==url){self.config.sources.push(Source {url,enabled:true});}
                            self.endpoint.clear();self.notice="Catálogo adicionado. Salve para aplicar.".into();
                        },
                        Err(_)=>self.notice="Use HTTPS público, sem senha ou parâmetros. HTTP é aceito apenas em loopback.".into(),
                    }
                }
            });
            ui.push_id("catalog-actions",|ui| {
                ui.checkbox(&mut self.config.offer_relay,"Oferecer relay público quando acessível");
                ui.small("Encaminhar conexões usa seu upload enquanto o app estiver aberto.");
                ui.small("Os catálogos recebem anúncios públicos assinados e temporários. Convites, conversas e chaves das salas não são enviados.");
                ui.horizontal(|ui| {
                    if ui.button("Salvar rede P2P").clicked() {
                        match core.action(|reply|Command::ConfigureDirectory(self.config.clone(),reply)) {
                            Ok(())=>{self.notice="Configurações de rede salvas.".into();},
                            Err(error)=>self.notice=error,
                        }
                    }
                    if ui.button("Sincronizar catálogos").clicked(){core.catalog_sync.notify_one();self.notice="Sincronização solicitada.".into();}
                    if ui.button("Fechar rede P2P").clicked(){close=true;}
                });
                if !self.notice.is_empty(){ui.label(&self.notice);}
            });
            egui::CollapsingHeader::new("Catálogo local").show(ui,|ui| {
                egui::ScrollArea::vertical().id_salt("catalog-nodes").max_height(180.0).show(ui,|ui| {
                    if let Some(view)=&self.view {
                        for status in &view.status {ui.label(&status.url);ui.label(format!("{} · {} nós recebidos",status.result,status.nodes));}
                        if view.nodes.is_empty(){ui.label("Nenhum nó público conhecido.");}
                        for node in &view.nodes {
                            ui.group(|ui| {
                                ui.label(&node.peer_id);
                                ui.label(if node.relay {"Capacidade: relay"} else {"Capacidade: descoberta"});
                                let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0,|value|value.as_secs());
                                if node.expires<=now {ui.label("Endereço salvo; anúncio expirado");}
                                for address in &node.addresses {ui.label(address.to_string());}
                            });
                        }
                    }
                });
            });
        });
        self.open = open && !close;
    }
}
