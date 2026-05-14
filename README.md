# 🦀 BAKOME Rust Discord Bot

## *Ultra‑fast, memory‑powered, AI‑ready – the open‑source Discord assistant for developers, traders, and communities*

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange)](https://www.rust-lang.org/)
[![Discord](https://img.shields.io/badge/Discord-Bot-5865F2)](https://discord.com)

---

## 🔥 Features

| Category | Capabilities |
|----------|--------------|
| **🧠 Memory** | Persistent SQLite storage – remembers conversations across restarts |
| **🤖 AI Chat** | DeepSeek API or local Ollama (Llama 3.2, Mistral) – private, no cloud dependency |
| **🔎 Web Search** | DuckDuckGo integration – get instant answers |
| **🖼️ Image Gen** | Pollinations.ai – generate images from prompts |
| **💰 Trading** | Live crypto prices (BTC, ETH, SOL, XAU) & forex rates (EUR/USD, etc.) |
| **🛡️ Moderation** | Kick, ban, clear, warn – with full audit log |
| **⚡ Hybrid Commands** | Slash commands + traditional prefix (`!`) – both supported |
| **📊 Dashboard** | Real‑time status, server stats, AI context length |
| **🔒 Anti‑Spam** | Rate limiting per user – protects your server |

---

## 🚀 Quick Start

### Prerequisites
- Rust 1.80+ ([install](https://rustup.rs))
- A Discord Bot token ([create one](https://discord.com/developers/applications))
- (Optional) DeepSeek API key or local Ollama instance

### Installation

```bash
git clone https://github.com/BAKOME-Hub/BAKOME_Rust_Discord_Bot.git
cd BAKOME_Rust_Discord_Bot
cp .env.example .env
# Edit .env with your tokens
cargo build --release
./target/release/bakome_rust_discord_bot
