//! # BAKOME Rust Discord Bot
//!
//! Bot Discord ultra‑rapide écrit en Rust (serenity).  
//! Fonctionnalités :
//! - Mémoire conversationnelle persistante (SQLite)
//! - IA conversationnelle (DeepSeek API ou Ollama local)
//! - Recherche web (DuckDuckGo)
//! - Génération d'images (Pollinations.ai)
//! - Prix crypto / forex (CoinGecko, ExchangeRate)
//! - Modération (kick, ban, clear, warn)
//! - Commandes slash + préfixe `!`
//! - Logs, anti‑spam, etc.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serenity::async_trait;
use serenity::builder::{
    CreateApplicationCommand, CreateCommand, CreateEmbed, CreateEmbedFooter,
    CreateInteractionResponse, CreateInteractionResponseMessage,
};
use serenity::model::application::interaction::{Interaction, InteractionResponseType};
use serenity::model::channel::Message;
use serenity::model::gateway::Ready;
use serenity::model::id::UserId;
use serenity::model::prelude::command::CommandType;
use serenity::prelude::*;
use serenity::utils::Colour;

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Row, SqlitePool};
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde_json::Value;
use tokio::sync::RwLock;
use tokio::time;

// -----------------------------------------------------------------------------
//  Configuration
// -----------------------------------------------------------------------------
struct Config {
    discord_token: String,
    deepseek_api_key: Option<String>,
    ollama_url: Option<String>,
    db_url: String,
    coingecko_api: String,
    forex_api: String,
}

impl Config {
    fn from_env() -> Self {
        dotenv::dotenv().ok();
        Self {
            discord_token: env::var("DISCORD_TOKEN").expect("Missing DISCORD_TOKEN"),
            deepseek_api_key: env::var("DEEPSEEK_API_KEY").ok(),
            ollama_url: env::var("OLLAMA_URL").ok(),
            db_url: env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:memory.db".to_string()),
            coingecko_api: "https://api.coingecko.com/api/v3".to_string(),
            forex_api: "https://api.exchangerate-api.com/v4/latest/USD".to_string(),
        }
    }
}

// -----------------------------------------------------------------------------
//  Base de données (mémoire conversationnelle + logs)
// -----------------------------------------------------------------------------
struct Database {
    pool: SqlitePool,
}

impl Database {
    async fn new(db_url: &str) -> Result<Self, sqlx::Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect(db_url)
            .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS conversations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
            )
            "#,
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS moderation_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                guild_id TEXT NOT NULL,
                admin_id TEXT NOT NULL,
                target_id TEXT NOT NULL,
                action TEXT NOT NULL,
                reason TEXT,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
            )
            "#,
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool })
    }

    async fn add_message(&self, user_id: &str, role: &str, content: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO conversations (user_id, role, content) VALUES (?, ?, ?)",
        )
        .bind(user_id)
        .bind(role)
        .bind(content)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_history(&self, user_id: &str, limit: i64) -> Result<Vec<(String, String)>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT role, content FROM conversations WHERE user_id = ? ORDER BY timestamp DESC LIMIT ?",
        )
        .bind(user_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }

    async fn log_mod_action(
        &self,
        guild_id: &str,
        admin_id: &str,
        target_id: &str,
        action: &str,
        reason: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO moderation_logs (guild_id, admin_id, target_id, action, reason) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(guild_id)
        .bind(admin_id)
        .bind(target_id)
        .bind(action)
        .bind(reason)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

// -----------------------------------------------------------------------------
//  Anti‑spam (simplifié)
// -----------------------------------------------------------------------------
type SpamTracker = Arc<RwLock<HashMap<UserId, VecDeque<Instant>>>>;

async fn is_spam(tracker: &SpamTracker, user_id: UserId, max_messages: usize, window_secs: u64) -> bool {
    let mut map = tracker.write().await;
    let now = Instant::now();
    let queue = map.entry(user_id).or_insert_with(VecDeque::new);
    // Nettoyer les anciens
    while let Some(&t) = queue.front() {
        if now.duration_since(t) > Duration::from_secs(window_secs) {
            queue.pop_front();
        } else {
            break;
        }
    }
    if queue.len() >= max_messages {
        true
    } else {
        queue.push_back(now);
        false
    }
}

// -----------------------------------------------------------------------------
//  Services externes (IA, recherche, images, crypto)
// -----------------------------------------------------------------------------
struct Services {
    http_client: Client,
    deepseek_key: Option<String>,
    ollama_url: Option<String>,
}

impl Services {
    fn new(deepseek_key: Option<String>, ollama_url: Option<String>) -> Self {
        Self {
            http_client: Client::new(),
            deepseek_key,
            ollama_url,
        }
    }

    // Appel à l'IA (DeepSeek ou Ollama)
    async fn ask_ai(&self, prompt: &str, context: &[(String, String)]) -> Result<String, String> {
        let system = "You are a helpful AI assistant specialized in programming, trading, cybersecurity, and open source. Answer concisely.";
        let mut messages = vec![serde_json::json!({"role": "system", "content": system})];
        for (role, content) in context {
            messages.push(serde_json::json!({"role": role, "content": content}));
        }
        messages.push(serde_json::json!({"role": "user", "content": prompt}));

        // Priorité à DeepSeek si clé présente
        if let Some(key) = &self.deepseek_key {
            let resp = self.http_client
                .post("https://api.deepseek.com/v1/chat/completions")
                .header("Authorization", format!("Bearer {}", key))
                .json(&serde_json::json!({
                    "model": "deepseek-chat",
                    "messages": messages,
                    "temperature": 0.7
                }))
                .send()
                .await
                .map_err(|e| format!("DeepSeek request failed: {}", e))?;
            let json: Value = resp.json().await.map_err(|e| format!("Invalid JSON: {}", e))?;
            if let Some(choice) = json["choices"].as_array().and_then(|a| a.get(0)) {
                if let Some(content) = choice["message"]["content"].as_str() {
                    return Ok(content.to_string());
                }
            }
            return Err("DeepSeek response missing content".to_string());
        }
        // Sinon Ollama local
        if let Some(url) = &self.ollama_url {
            let prompt_text = messages.iter().map(|m| format!("{}: {}", m["role"], m["content"])).collect::<Vec<_>>().join("\n");
            let resp = self.http_client
                .post(&format!("{}/api/generate", url))
                .json(&serde_json::json!({
                    "model": "llama3.2:3b",
                    "prompt": prompt_text,
                    "stream": false
                }))
                .send()
                .await
                .map_err(|e| format!("Ollama request failed: {}", e))?;
            let json: Value = resp.json().await.map_err(|e| format!("Invalid JSON: {}", e))?;
            if let Some(response) = json["response"].as_str() {
                return Ok(response.to_string());
            }
            return Err("Ollama response missing".to_string());
        }
        Err("No AI service configured (DEEPSEEK_API_KEY or OLLAMA_URL)".to_string())
    }

    // Recherche web (DuckDuckGo html fallback)
    async fn web_search(&self, query: &str) -> Result<Vec<String>, String> {
        let url = format!("https://html.duckduckgo.com/html/?q={}", urlencoding::encode(query));
        let resp = self.http_client.get(&url).send().await.map_err(|e| e.to_string())?;
        let html = resp.text().await.map_err(|e| e.to_string())?;
        // Extraction simple avec regex (on prend les titres dans des balises <a class="result__a">)
        let re = regex::Regex::new(r#"<a[^>]+class="result__a"[^>]*href="([^"]+)"[^>]*>([^<]+)</a>"#).unwrap();
        let mut results = Vec::new();
        for cap in re.captures_iter(&html) {
            let title = cap[2].to_string();
            let link = cap[1].to_string();
            results.push(format!("**{}**\n{}", title, link));
            if results.len() >= 3 {
                break;
            }
        }
        Ok(results)
    }

    // Génération d'image (Pollinations.ai gratuit)
    async fn generate_image(&self, prompt: &str) -> Result<String, String> {
        let encoded = urlencoding::encode(prompt);
        Ok(format!("https://image.pollinations.ai/prompt/{}", encoded))
    }

    // Prix crypto (CoinGecko)
    async fn crypto_price(&self, symbol: &str) -> Result<String, String> {
        let ids = match symbol.to_lowercase().as_str() {
            "btc" => "bitcoin",
            "eth" => "ethereum",
            "sol" => "solana",
            "xau" => "tether-gold", // approximatif
            _ => return Err("Symbole non supporté (BTC, ETH, SOL, XAU)".to_string()),
        };
        let url = format!("{}/simple/price?ids={}&vs_currencies=usd", self.coingecko_api, ids);
        let resp = self.http_client.get(&url).send().await.map_err(|e| e.to_string())?;
        let json: Value = resp.json().await.map_err(|e| e.to_string())?;
        if let Some(price) = json[ids]["usd"].as_f64() {
            Ok(format!("**{}** : ${:.2}", symbol.to_uppercase(), price))
        } else {
            Err("Prix non disponible".to_string())
        }
    }

    // Forex (taux EUR/USD, GBP/USD, etc.)
    async fn forex_rate(&self, from: &str, to: &str) -> Result<String, String> {
        let url = format!("{}/latest/{}", self.forex_api, from.to_uppercase());
        let resp = self.http_client.get(&url).send().await.map_err(|e| e.to_string())?;
        let json: Value = resp.json().await.map_err(|e| e.to_string())?;
        if let Some(rate) = json["rates"][to.to_uppercase()].as_f64() {
            Ok(format!("1 {} = {:.4} {}", from.to_uppercase(), rate, to.to_uppercase()))
        } else {
            Err("Paire non trouvée".to_string())
        }
    }
}

// -----------------------------------------------------------------------------
//  Handler principal du bot
// -----------------------------------------------------------------------------
struct BotHandler {
    db: Database,
    services: Services,
    spam_tracker: SpamTracker,
    prefix: String,
}

#[async_trait]
impl EventHandler for BotHandler {
    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }
        // Anti‑spam
        if is_spam(&self.spam_tracker, msg.author.id, 5, 5).await {
            let _ = msg.channel_id.say(&ctx.http, "⏳ Ralentissez !").await;
            return;
        }
        // Sauvegarde en mémoire
        let user_id = msg.author.id.to_string();
        let _ = self.db.add_message(&user_id, "user", &msg.content).await;

        // Réponse si mention du bot
        if msg.mentions_user_id(ctx.cache.current_user().id).unwrap_or(false) {
            let history = self.db.get_history(&user_id, 10).await.unwrap_or_default();
            let context: Vec<(String, String)> = history.into_iter().map(|(role, content)| (role, content)).collect();
            match self.services.ask_ai(&msg.content, &context).await {
                Ok(answer) => {
                    let _ = self.db.add_message(&user_id, "assistant", &answer).await;
                    let _ = msg.reply(&ctx.http, answer).await;
                }
                Err(e) => {
                    let _ = msg.reply(&ctx.http, format!("❌ Erreur IA : {}", e)).await;
                }
            }
            return;
        }

        // Commandes préfixe `!`
        if let Some(text) = msg.content.strip_prefix(&self.prefix) {
            let parts: Vec<&str> = text.split_whitespace().collect();
            if parts.is_empty() {
                return;
            }
            match parts[0] {
                "ping" => {
                    let _ = msg.reply(&ctx.http, "🏓 Pong !").await;
                }
                "help" => {
                    let help_text = "**Commandes disponibles**\n\
                                     `!ping` - Latence\n\
                                     `!search <query>` - Recherche web\n\
                                     `!image <prompt>` - Génère une image\n\
                                     `!crypto <btc/eth/sol>` - Prix crypto\n\
                                     `!forex <EUR> <USD>` - Taux de change\n\
                                     `!kick @user [reason]` - Expulse\n\
                                     `!ban @user [reason]` - Bannit\n\
                                     `!clear <n>` - Supprime n messages\n\
                                     `/ask <question>` - Pose une question à l'IA\n\
                                     `/help` - Aide des commandes slash";
                    let _ = msg.reply(&ctx.http, help_text).await;
                }
                "search" => {
                    if parts.len() < 2 {
                        let _ = msg.reply(&ctx.http, "Usage: `!search <query>`").await;
                        return;
                    }
                    let query = parts[1..].join(" ");
                    match self.services.web_search(&query).await {
                        Ok(results) => {
                            if results.is_empty() {
                                let _ = msg.reply(&ctx.http, "Aucun résultat trouvé.").await;
                            } else {
                                let _ = msg.reply(&ctx.http, results.join("\n\n")).await;
                            }
                        }
                        Err(e) => {
                            let _ = msg.reply(&ctx.http, format!("Erreur recherche : {}", e)).await;
                        }
                    }
                }
                "image" => {
                    if parts.len() < 2 {
                        let _ = msg.reply(&ctx.http, "Usage: `!image <prompt>`").await;
                        return;
                    }
                    let prompt = parts[1..].join(" ");
                    match self.services.generate_image(&prompt).await {
                        Ok(url) => {
                            let _ = msg.channel_id.send_message(&ctx.http, |m| {
                                m.embed(|e| {
                                    e.title("🖼️ Image générée")
                                        .image(url)
                                        .footer(|f| f.text(prompt))
                                })
                            }).await;
                        }
                        Err(e) => {
                            let _ = msg.reply(&ctx.http, format!("Erreur génération : {}", e)).await;
                        }
                    }
                }
                "crypto" => {
                    if parts.len() < 2 {
                        let _ = msg.reply(&ctx.http, "Usage: `!crypto <btc/eth/sol/xau>`").await;
                        return;
                    }
                    match self.services.crypto_price(parts[1]).await {
                        Ok(price) => { let _ = msg.reply(&ctx.http, price).await; }
                        Err(e) => { let _ = msg.reply(&ctx.http, e).await; }
                    }
                }
                "forex" => {
                    if parts.len() < 3 {
                        let _ = msg.reply(&ctx.http, "Usage: `!forex <EUR> <USD>`").await;
                        return;
                    }
                    match self.services.forex_rate(parts[1], parts[2]).await {
                        Ok(rate) => { let _ = msg.reply(&ctx.http, rate).await; }
                        Err(e) => { let _ = msg.reply(&ctx.http, e).await; }
                    }
                }
                "kick" => {
                    if msg.guild_id.is_none() {
                        let _ = msg.reply(&ctx.http, "Cette commande n'est utilisable que sur un serveur.").await;
                        return;
                    }
                    if let Some(member) = msg.mentions.first() {
                        let reason = if parts.len() > 2 { parts[2..].join(" ") } else { "Aucune raison".to_string() };
                        let guild = msg.guild(&ctx.cache).unwrap();
                        let _ = guild.kick_with_reason(&ctx.http, member, &reason).await;
                        let _ = msg.reply(&ctx.http, format!("{} a été expulsé. Raison : {}", member, reason)).await;
                        let _ = self.db.log_mod_action(&msg.guild_id.unwrap().to_string(), &msg.author.id.to_string(), &member.id.to_string(), "kick", &reason).await;
                    } else {
                        let _ = msg.reply(&ctx.http, "Mentionnez un membre à expulser.").await;
                    }
                }
                "ban" => {
                    if msg.guild_id.is_none() {
                        let _ = msg.reply(&ctx.http, "Cette commande n'est utilisable que sur un serveur.").await;
                        return;
                    }
                    if let Some(member) = msg.mentions.first() {
                        let reason = if parts.len() > 2 { parts[2..].join(" ") } else { "Aucune raison".to_string() };
                        let guild = msg.guild(&ctx.cache).unwrap();
                        let _ = guild.ban_with_reason(&ctx.http, member, 0, &reason).await;
                        let _ = msg.reply(&ctx.http, format!("{} a été banni. Raison : {}", member, reason)).await;
                        let _ = self.db.log_mod_action(&msg.guild_id.unwrap().to_string(), &msg.author.id.to_string(), &member.id.to_string(), "ban", &reason).await;
                    } else {
                        let _ = msg.reply(&ctx.http, "Mentionnez un membre à bannir.").await;
                    }
                }
                "clear" => {
                    if let Some(num) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                        let limit = num.min(100);
                        let _ = msg.channel_id.delete_messages(&ctx.http, limit).await;
                        let _ = msg.reply(&ctx.http, format!("{} messages supprimés.", limit)).await;
                    } else {
                        let _ = msg.reply(&ctx.http, "Usage: `!clear <n>`").await;
                    }
                }
                _ => {}
            }
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        if let Interaction::ApplicationCommand(command) = interaction {
            let command_name = command.data.name.as_str();
            let user_id = command.user.id.to_string();
            let options = &command.data.options;

            let result = match command_name {
                "ask" => {
                    let prompt = options.iter().find(|o| o.name == "question").and_then(|o| o.value.as_str()).unwrap_or("");
                    let history = self.db.get_history(&user_id, 10).await.unwrap_or_default();
                    let context: Vec<(String, String)> = history.into_iter().map(|(role, content)| (role, content)).collect();
                    match self.services.ask_ai(prompt, &context).await {
                        Ok(answer) => {
                            let _ = self.db.add_message(&user_id, "assistant", &answer).await;
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().embed(
                                    CreateEmbed::new()
                                        .title("🤖 Réponse")
                                        .description(answer)
                                        .colour(Colour::BLURPLE)
                                        .footer(CreateEmbedFooter::new("BAKOME AI"))
                                )
                            )
                        }
                        Err(e) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(format!("❌ Erreur : {}", e)).ephemeral(true)
                        ),
                    }
                }
                "help" => {
                    let embed = CreateEmbed::new()
                        .title("📚 Commandes slash")
                        .description("/ask <question> – Pose une question à l'IA\n/help – Aide\n/ping – Latence\n/search <query> – Recherche web\n/image <prompt> – Génère une image\n/crypto <symbol> – Prix crypto\n/forex <from> <to> – Taux de change\n/kick, /ban, /clear – Modération")
                        .colour(Colour::ORANGE);
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new().embed(embed).ephemeral(true)
                    )
                }
                "ping" => {
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new().content("🏓 Pong !").ephemeral(true)
                    )
                }
                "search" => {
                    let query = options.iter().find(|o| o.name == "query").and_then(|o| o.value.as_str()).unwrap_or("");
                    match self.services.web_search(query).await {
                        Ok(res) => {
                            let content = if res.is_empty() { "Aucun résultat".to_string() } else { res.join("\n\n") };
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().content(content).ephemeral(true)
                            )
                        }
                        Err(e) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(format!("Erreur : {}", e)).ephemeral(true)
                        ),
                    }
                }
                "image" => {
                    let prompt = options.iter().find(|o| o.name == "prompt").and_then(|o| o.value.as_str()).unwrap_or("");
                    match self.services.generate_image(prompt).await {
                        Ok(url) => {
                            let embed = CreateEmbed::new()
                                .title("🖼️ Image générée")
                                .image(url)
                                .footer(CreateEmbedFooter::new(prompt));
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().embed(embed)
                            )
                        }
                        Err(e) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(format!("Erreur : {}", e)).ephemeral(true)
                        ),
                    }
                }
                "crypto" => {
                    let symbol = options.iter().find(|o| o.name == "symbol").and_then(|o| o.value.as_str()).unwrap_or("");
                    match self.services.crypto_price(symbol).await {
                        Ok(price) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(price)
                        ),
                        Err(e) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(e).ephemeral(true)
                        ),
                    }
                }
                "forex" => {
                    let from = options.iter().find(|o| o.name == "from").and_then(|o| o.value.as_str()).unwrap_or("EUR");
                    let to = options.iter().find(|o| o.name == "to").and_then(|o| o.value.as_str()).unwrap_or("USD");
                    match self.services.forex_rate(from, to).await {
                        Ok(rate) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(rate)
                        ),
                        Err(e) => CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(e).ephemeral(true)
                        ),
                    }
                }
                "kick" => {
                    let target = options.iter().find(|o| o.name == "user").and_then(|o| o.value.as_str());
                    let reason = options.iter().find(|o| o.name == "reason").and_then(|o| o.value.as_str()).unwrap_or("Aucune raison");
                    if let Some(target_str) = target {
                        // parsing du mention <@123456>
                        let user_id = target_str.trim_start_matches("<@").trim_end_matches(">").parse::<u64>().ok();
                        if let Some(guild_id) = command.guild_id {
                            if let Some(member) = guild_id.member(&ctx.http, UserId::from(user_id.unwrap())).await.ok() {
                                let _ = member.kick_with_reason(&ctx.http, reason).await;
                                let _ = self.db.log_mod_action(&guild_id.to_string(), &command.user.id.to_string(), &member.user.id.to_string(), "kick", reason).await;
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new().content(format!("✅ {} a été expulsé.", member.user.name))
                                )
                            } else {
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new().content("❌ Membre introuvable.").ephemeral(true)
                                )
                            }
                        } else {
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().content("❌ Commande uniquement sur serveur.").ephemeral(true)
                            )
                        }
                    } else {
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content("❌ Mentionnez un membre.").ephemeral(true)
                        )
                    }
                }
                "ban" => {
                    let target = options.iter().find(|o| o.name == "user").and_then(|o| o.value.as_str());
                    let reason = options.iter().find(|o| o.name == "reason").and_then(|o| o.value.as_str()).unwrap_or("Aucune raison");
                    if let Some(target_str) = target {
                        let user_id = target_str.trim_start_matches("<@").trim_end_matches(">").parse::<u64>().ok();
                        if let Some(guild_id) = command.guild_id {
                            if let Some(member) = guild_id.member(&ctx.http, UserId::from(user_id.unwrap())).await.ok() {
                                let _ = member.ban_with_reason(&ctx.http, 0, reason).await;
                                let _ = self.db.log_mod_action(&guild_id.to_string(), &command.user.id.to_string(), &member.user.id.to_string(), "ban", reason).await;
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new().content(format!("✅ {} a été banni.", member.user.name))
                                )
                            } else {
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new().content("❌ Membre introuvable.").ephemeral(true)
                                )
                            }
                        } else {
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().content("❌ Commande uniquement sur serveur.").ephemeral(true)
                            )
                        }
                    } else {
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content("❌ Mentionnez un membre.").ephemeral(true)
                        )
                    }
                }
                "clear" => {
                    let amount = options.iter().find(|o| o.name == "amount").and_then(|o| o.value.as_u64()).unwrap_or(10);
                    let limit = amount.min(100);
                    if let Some(channel) = command.channel_id {
                        let messages = channel.messages(&ctx.http, |r| r.limit(limit)).await;
                        if let Ok(msgs) = messages {
                            let _ = channel.delete_messages(&ctx.http, msgs).await;
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().content(format!("✅ {} messages supprimés.", limit)).ephemeral(true)
                            )
                        } else {
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new().content("❌ Erreur lors de la suppression.").ephemeral(true)
                            )
                        }
                    } else {
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content("❌ Impossible de trouver le salon.").ephemeral(true)
                        )
                    }
                }
                _ => CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new().content("Commande inconnue").ephemeral(true)
                ),
            };
            if let Err(why) = command.create_response(&ctx.http, result).await {
                eprintln!("Erreur réponse slash : {:?}", why);
            }
        }
    }

    async fn ready(&self, _ctx: Context, ready: Ready) {
        println!("✅ Bot connecté en tant que {}", ready.user.name);
    }
}

// -----------------------------------------------------------------------------
//  Enregistrement des commandes slash (à exécuter une fois)
// -----------------------------------------------------------------------------
async fn register_slash_commands(ctx: &Context) -> Result<(), serenity::Error> {
    let commands = vec![
        CreateCommand::new("ask").description("Pose une question à l'IA").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "question", "Votre question").required(true),
        ),
        CreateCommand::new("help").description("Affiche l'aide"),
        CreateCommand::new("ping").description("Test la latence"),
        CreateCommand::new("search").description("Recherche web").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "query", "Termes de recherche").required(true),
        ),
        CreateCommand::new("image").description("Génère une image").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "prompt", "Description de l'image").required(true),
        ),
        CreateCommand::new("crypto").description("Prix d'une crypto").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "symbol", "btc, eth, sol, xau").required(true),
        ),
        CreateCommand::new("forex").description("Taux de change").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "from", "Devise source (EUR)").required(true),
        ).add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "to", "Devise cible (USD)").required(true),
        ),
        CreateCommand::new("kick").description("Expulse un membre").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::User, "user", "Membre à expulser").required(true),
        ).add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "reason", "Raison de l'expulsion").required(false),
        ),
        CreateCommand::new("ban").description("Bannit un membre").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::User, "user", "Membre à bannir").required(true),
        ).add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::String, "reason", "Raison du bannissement").required(false),
        ),
        CreateCommand::new("clear").description("Supprime des messages").add_option(
            CreateApplicationCommandOption::new(serenity::model::application::command::CommandOptionType::Integer, "amount", "Nombre de messages (max 100)").required(true),
        ),
    ];
    let http = &ctx.http;
    for cmd in commands {
        if let Err(why) = http.create_global_command(cmd).await {
            eprintln!("Erreur enregistrement commande: {:?}", why);
        }
    }
    Ok(())
}

// -----------------------------------------------------------------------------
//  main
// -----------------------------------------------------------------------------
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenv::dotenv().ok();
    let config = Config::from_env();
    let db = Database::new(&config.db_url).await?;
    let services = Services::new(config.deepseek_api_key, config.ollama_url);
    let spam_tracker = Arc::new(RwLock::new(HashMap::new()));

    let handler = BotHandler {
        db,
        services,
        spam_tracker,
        prefix: "!".to_string(),
    };

    let mut client = Client::builder(&config.discord_token)
        .event_handler(handler)
        .intents(GatewayIntents::non_privileged() | GatewayIntents::MESSAGE_CONTENT | GatewayIntents::GUILD_MEMBERS)
        .await?;

    // Enregistrement des commandes slash une fois connecté
    let http = client.cache_and_http.http.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if let Err(e) = register_slash_commands(&serenity::client::Context::new(http, None)).await {
            eprintln!("Erreur enregistrement slash: {}", e);
        }
    });

    if let Err(why) = client.start().await {
        eprintln!("Erreur client : {:?}", why);
    }

    Ok(())
}
