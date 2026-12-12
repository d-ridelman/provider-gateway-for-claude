# ADR-035. Вход в провайдера через аккаунт: подписка вместо ключа API

- Status: Accepted (состав одобрен владельцем 2026-12-12: ChatGPT, GitHub Copilot, OpenRouter,
  шаблон Kimi Code по ключу; живой вход на учётках владельца не проверялся)
- Date: 2026-12-12

## Context
Провайдер в PGC подключается только ключом API: ключ лежит в Credential Manager под ID
провайдера (`store::set_key`), приложение кладёт его в `ProviderConfig::api_key`, шлюз шлёт
его как есть (`openai::upstream_headers`, `passthrough`, `probe`). Часть провайдеров даёт
работать по подписке, если войти аккаунтом: OAuth device flow (код на странице провайдера)
или код авторизации с PKCE и возвратом на `127.0.0.1`. Тогда вместо ключа шлюз ходит с
access-токеном, который живёт от минут до часов и обновляется refresh-токеном.

Что мешает положить токен на место ключа:

- **Credential Manager не вмещает пару токенов.** `keyring` 3.6 пишет пароль в UTF-16, а
  `CRED_MAX_CREDENTIAL_BLOB_SIZE` — 2560 байт, то есть 1280 символов. Access- и id-токены в
  виде JWT бывают по 1–2 тысячи символов каждый.
- **Ключ в шлюзе неизменен.** `Provider::api_key` — строка, скопированная при старте.
  Токен же меняется под нагрузкой, а у части провайдеров refresh-токен одноразовый: каждый
  refresh выдаёт новый, и старый больше не принимают. Потерянный новый токен — выход из
  аккаунта.
- **Отказы подписки другие.** Исчерпанное окно подписки сбрасывается через часы, отозванный
  вход не лечится повтором. Claude Code должен понять это по словам Anthropic (ADR-003), а не
  долбить провайдера.

Каких провайдеров подключаем и что о них известно (flow, чей `client_id`, формат запросов,
политика), — в таблице, которую владелец одобряет до кода (заметки этапа). Этот ADR — общий
механизм и маршруты только для одобренных провайдеров.

## Decision
- **Способ входа — свойство провайдера.** В `ProviderConfig` появляется `account` — вид
  входа (`chatgpt`, `copilot`, …). Нет поля — ключ API, как сейчас. Адрес, `client_id`,
  scopes и формат запросов для каждого вида заданы в коде (`ctp-gateway/src/account/`), не в
  конфиге: человек выбирает пресет «… (подписка)», а не вписывает OAuth-параметры.
- **Секрет — по-прежнему одна запись Credential Manager под ID провайдера**, только вместо
  ключа там маленький JSON: refresh-токен (или долгоживущий токен входа, если refresh нет) и
  ID аккаунта, если он нужен в заголовках. Access-токен живёт только в памяти и при старте
  PGC получается refresh-ом. Так без изменений работают переименование и удаление провайдера
  (`save_provider_in`, `delete_provider_in`): они уже переносят и стирают запись по ID. Запись
  длиннее 1280 символов — отказ входа с понятным текстом, а не обрезанный токен. В
  `config.json` — только то, что не секрет: что вход выполнен, имя аккаунта и план для формы.
- **Шлюз берёт токен через `Account`, а не строку.** У `Provider` рядом с `api_key`
  появляется `account: Option<Arc<Account>>`. `Account::bearer()` отдаёт действующий
  access-токен и обновляет его, если до конца срока меньше 5 минут. Обновление одно на всех:
  параллельные запросы ждут его под одним `tokio::sync::Mutex`, а не рефрешат каждый сам.
  Новый refresh-токен шлюз отдаёт приложению колбэком, и оно пишет его в Credential Manager
  **до** того, как токен пойдёт в запрос. Если запись не удалась, токен в памяти всё равно
  работает до перезапуска, а в журнале и в форме — предупреждение «войдите заново после
  перезапуска». На `401` провайдера шлюз делает один принудительный refresh и один повтор
  запроса. Второй `401` или отказ refresh (`invalid_grant`) — отказ клиенту. Отдельный
  бинарник `ctp-gateway` (без приложения) остаётся только с ключами.
- **Секреты в ошибках вырезаются по текущему токену.** `without_secret*` получает все
  секреты провайдера: ключ, действующий access- и refresh-токен.
- **Вход — в приложении, а не в шлюзе.** Команды `account_login` (начать: вернуть код и
  ссылку или открыть браузер), `account_status` (опрос из окна, как `status`),
  `account_cancel`, `account_logout`. Device flow опрашивает провайдера с его `interval`,
  на `slow_down` прибавляет 5 с, на `expires_in` останавливается. Возврат на `127.0.0.1`
  (только там, где нет device flow): слушаем только loopback и только на время входа,
  сверяем `state`, принимаем один ответ, через 5 минут закрываемся. Где провайдер даёт оба
  варианта, берём device flow: ему не нужен свободный порт, который может держать сам CLI
  провайдера.
- **Ошибки — словами Anthropic (ADR-003), новых статусов нет:**
  - вход отозван или истёк (refresh отклонён, второй `401`) → `401 authentication_error`, к
    тексту провайдера добавлено «войдите заново в PGC: форма провайдера → Войти». Совет
    Claude Code про `/login` тут неверен, как и у Ollama (`error::classify`);
  - исчерпано окно подписки → `429 rate_limit_error` и `retry-after` в секундах до сброса.
    Больше 60 с — Claude Code перестаёт повторять и показывает ошибку, провайдера он не
    долбит. В тексте — когда сброс. Провайдер не назвал время сброса — `x-should-retry:
    false` вместо `retry-after`: повтор через секунды всё равно не пройдёт. Это не
    расходится с решением «квота — 402 вместо `x-should-retry`» (отчёт 1p/3p, рекомендация
    1): 402 остаётся для денег, а у окна подписки платить не за что, оно сбросится само, и
    карточка «Billing issue» Desktop была бы неправдой. Свои тексты — без слов «usage
    limit», по той же рекомендации 1;
  - кончились кредиты или деньги → `402 billing_error`, как уже сейчас (`quota_exhausted`);
  - у аккаунта нет нужной подписки или модели → `403 permission_error`;
  - каждый новый вид отказа — правило в `error.rs` и тест.
- **Форма провайдера.** Пресеты с входом через аккаунт показывают вместо поля ключа блок
  «Вход»: кнопка «Войти через аккаунт» → код крупно, кнопка «Скопировать», ссылка «Открыть
  страницу входа», «Отмена» и ожидание; после входа — «Вход выполнен: аккаунт (план)» и
  «Выйти». «Выйти» стирает запись в Credential Manager. Токен ChatGPT заодно отзывается у
  OpenAI (`revocation_endpoint`); у GitHub отзыв требует секрета приложения, его у PGC нет —
  форма говорит, где отозвать доступ самому. «Загрузить модели» и «Проверить» ходят с тем же
  `Account`, что шлюз: одноразовый refresh-токен не обновляют два хозяина. Блок отдельный:
  форма может перестроиться, он переезжает целиком.
- **Вход до сохранения формы.** Вход выдаёт квитанцию: секрет и `Account` живут в памяти
  приложения, пока форму не сохранили, как введённый, но не сохранённый ключ. «Сохранить»
  пишет секрет под ID провайдера тем же путём, что ключ (с откатом при сбое записи
  конфига), и с этого момента `Account` пишет обновлённые токены туда же.
- **Вход, который выдаёт ключ** (OpenRouter), — не `Account`: приложение кладёт полученный
  ключ в Credential Manager, как введённый руками, и дальше всё как сейчас.
- **Только свой `client_id`.** PGC не входит под `client_id` чужого CLI (Codex, gemini-cli,
  Claude Code, Kimi Code, Qwen Code, Grok CLI): провайдер может отозвать его в любой момент, а
  у Google и Anthropic это прямо запрещено.

### Маршруты (каждый — только если владелец одобрил провайдера)

- **ChatGPT, Sign in with ChatGPT для open-source приложений** (официально, preview).
  - Вход: PKCE S256 в браузере, возврат на `http://127.0.0.1:<свободный порт>/auth/callback`,
    `resource=https://api.openai.com/v1`, scopes `openid profile email offline_access
    resource.invoke chatgpt.tokens.use.direct`. Первый вход — `client_id=dynamic_agent_client`
    с `agent_name_hint=Provider Gateway for Claude` и `ext_agent_host_id=urn:uuid:<v4>`; UUID
    создаётся один раз на компьютер и лежит в `config.json`. Выданный `oaiapp_…` приходит в
    возврате (`client_id`), хранится рядом с провайдером (не секрет) и идёт в повторные
    входы; возврат с другим `client_id` отвергается. Обмен кода и refresh —
    `POST auth.openai.com/api/accounts/oauth/token`, form, с выданным `client_id` и тем же
    `resource`. Без `chatgpt.tokens.use.direct` в выданных scopes вход считается
    неудачным: «в ChatGPT не разрешено использовать план в этом приложении».
    Источники: developers.openai.com/siwc/token-sharing-open-source (sign-in,
    profiles-and-sessions, token-reference, errors-and-recovery).
  - Запросы: `POST https://api.openai.com/v1/responses`. Новый модуль
    `openai/responses.rs` переводит уже собранное тело chat completions в Responses
    (system → `instructions`, сообщения и вызовы инструментов → элементы `input`,
    `reasoning_effort` → `reasoning.effort`, `stream:true`, `store:false`; без
    `max_tokens`, `temperature`, `top_p`), а события потока Responses — в куски chat
    completions для готового `StreamTranslator`. Так перевод Anthropic ↔ chat completions,
    лесенка капризов моделей (`adapt`) и имена инструментов остаются одни на всех. Поток без
    `response.completed` — обрыв (событие `error`). Неструйный запрос клиента шлюз всё равно
    шлёт потоком и собирает в целый ответ.
  - Модели: `GET /v1/models`, из `models[]` только `visibility == "list"`, ID — `slug`.
  - Ошибки: `subscription_sharing_usage_limit_exceeded` (429) — лимит без времени сброса;
    `subscription_sharing_user_not_eligible` (403) — нет подходящего плана;
    `subscription_sharing_invalid_user` (401) и отказ refresh — войти заново;
    `subscription_sharing_usage_unavailable` (503) — как перегрузка, 529.
- **GitHub Copilot.**
  - Вход: device flow GitHub (`github.com/login/device/code`, `login/oauth/access_token`,
    `Accept: application/json`) с `client_id` OAuth App PGC, scope `read:user`. `client_id`
    — константа в коде (`COPILOT_CLIENT_ID`): владелец регистрирует OAuth App с включённым
    device flow и вписывает его перед релизом; пустая — вход отказывает сразу, «в этой сборке
    нет client_id GitHub», без запроса к GitHub. Поля в форме нет: свой OAuth App каждому
    человеку не нужен. Затем `GET api.github.com/copilot_internal/user` (не документирован,
    по клиенту OpenCode — официального партнёра GitHub): `chat_enabled: false` — отказ входа
    «у аккаунта нет Copilot»; `endpoints.api` — адрес провайдера в форме. Токен GitHub идёт
    в запросы как `Bearer` без обмена. Новые OAuth App с 2026-08-14 по умолчанию получают
    истекающие токены (8 ч, refresh на 6 месяцев, одноразовый; без секрета, раз токен из
    device flow) — `Account` обновляет их, как остальные. Бессрочный токен — частный случай
    того же `Account`, без refresh. Источник: docs.github.com/en/apps/oauth-apps
    (authorizing-oauth-apps, refreshing user access tokens).
  - Запросы: один провайдер, путь по модели. Модели `claude-*` — сквозной путь
    `<endpoints.api>/v1/messages` (`Authorization: Bearer` вместо `x-api-key`;
    `anthropic-beta` — только известные Copilot префиксы), остальные — OpenAI-путь
    `<endpoints.api>/chat/completions`. Заголовки: `X-GitHub-Api-Version`,
    `Openai-Intent: conversation-edits`. `x-initiator` не шлём: с 2026-06 Copilot считает
    AI-кредиты по токенам, а не по запросам. `Copilot-Integration-Id` чужих клиентов не
    подставляем.
  - Ошибки: `quota_exceeded`, `overage_limit_reached` и соседние приходят 402 — это уже
    `402 billing_error`; `user_*_rate_limited` (429) — как есть, с `retry-after`.
- **OpenRouter.** Кнопка «Войти в OpenRouter» рядом с полем ключа: PKCE на
  `openrouter.ai/auth?callback_url=http://localhost:<порт>/callback` (OpenRouter документирует
  `localhost` на любом порту; приложение слушает `127.0.0.1` и `[::1]`), `key_label`,
  обмен кода на ключ — `POST /api/v1/auth/keys` с `{code, code_verifier,
  code_challenge_method: "S256"}`. Ключ — обычный, дальше как с введённым. Отзыв — на
  openrouter.ai в списке ключей. Источник: openrouter.ai/docs/guides/overview/auth/oauth.
- **Kimi Code** — без OAuth: для сторонних программ Kimi даёт ключ из Kimi Code Console.
  Шаблон «Kimi Code (подписка, ключ)»: Anthropic, `https://api.kimi.ai/coding` (для Китая —
  `api.kimi.com`), модели `k3.1-pro`, `k3.1-pro[1m]`. User-Agent — тот, что прислал Claude
  Code: подмена — нарушение правил Kimi. Источник: kimi.com/code/docs/en/third-party-tools/claude-code.

## Consequences
- Подписка работает без ключа API, ключи по-прежнему только в Credential Manager.
- После перезапуска PGC первый запрос ждёт refresh (сотни миллисекунд).
- Одноразовый refresh-токен и сбой записи в Credential Manager — выход из аккаунта после
  перезапуска. Предупреждение показывается, но вход придётся повторить.
- Провайдеры, которые пускают сторонних только под `client_id` своего CLI (Gemini, Claude
  Pro/Max, Kimi, Qwen, Grok), входа через аккаунт в PGC не получают. Подписку Kimi и
  других, у кого есть ключ для сторонних программ, по-прежнему подключают ключом.
- Перевод ChatGPT идёт через chat completions, а там некуда положить зашифрованное
  рассуждение (`reasoning.encrypted_content`). При `store:false` вернуть его модели можно
  только им, поэтому рассуждение между вызовами инструментов теряется: модель думает
  заново на каждом шаге. Цена — токены и качество длинных цепочек; плата за то, что
  перевод Anthropic ↔ chat completions остаётся один. Если окажется дорого — прямой перевод
  Anthropic ↔ Responses отдельным ADR.
- Sign in with ChatGPT — preview: OpenAI может поменять условия, а Copilot может не отдать
  модели Claude приложению без `Copilot-Integration-Id` своих клиентов. Оба риска видны
  только вживую.
- Проверить вживую может только человек с подпиской: тесты закрывают refresh, истёкший
  токен, отказ пользователя и таймаут device flow на заглушке `wiremock`.
