# Локальный сервер rcdesk с Active Directory

Свой сервер rcdesk для организации с доменом AD: техподдержка входит доменной
учёткой и видит общий список компьютеров.

Полная инструкция: https://rcdesk.app/local-server.html (та же страница есть на
самом локальном сервере: `https://<имя сервера>/local-server.html`).

Файлы каталога (публикуются на сайте как `https://rcdesk.app/local/<имя>` при сборке веба):

- `docker-compose.yml` — запуск сервера (`/local/docker-compose.yml`);
- `.env.example` — шаблон настроек (`/local/env.example`);
- `gpo-install.cmd` — сценарий установки rcdesk через GPO (`/local/gpo-install.cmd`);
- `tls/` — сертификаты (корневой сертификат домена, при необходимости пара сервера).
