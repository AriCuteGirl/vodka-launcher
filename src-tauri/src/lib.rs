mod accounts;
mod chat;
mod error;
// Host programs only run from an AppImage on Linux, but the helper is harmless elsewhere.
#[cfg_attr(windows, allow(dead_code))]
mod host;
mod luduvo;
mod playtime;
#[cfg(not(windows))]
mod instances;
#[cfg(windows)]
#[path = "instances_windows.rs"]
mod instances;
// On Windows only its shared pieces are used; the Mocktail-specific parsing stays for Linux.
#[cfg_attr(windows, allow(dead_code))]
mod mocktail;
mod roblox_api;
mod settings;
mod tweaks;
// Used by the Windows build; its logic is tested everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
mod winclient;
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_player;

use error::{AppError, Result};
use instances::{InstanceView, SharedManager};
use mocktail::detect::MocktailStatus;
use roblox_api::{Chart, Game, GameStanding, Item, Outfit, Person, Presence, User};
use serde::{Deserialize, Serialize};
use settings::{SavedAccount, Settings};
use std::path::PathBuf;
use tweaks::LaunchOptions;
use tauri::{AppHandle, Manager, State};

pub struct AppState {
    pub api: roblox_api::Client,
    pub luduvo: luduvo::Client,
    pub chat: chat::Client,
    pub instances: SharedManager,
    /// The account this window is using. Kept per running Vodka, so two Vodka windows can use
    /// two different accounts; the settings file only remembers which one to start with.
    pub active: std::sync::Mutex<Option<u64>>,
    pub playtime: playtime::Store,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountView {
    id: u64,
    name: String,
    display_name: String,
    avatar_url: Option<String>,
    active: bool,
    presence: Option<Presence>,
    in_vodka_game: bool,
    /// Roblox client version of this account's profile; `None` before its first game.
    client_version: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Flags {
    onboarded: Option<bool>,
    multi_instance_accepted: Option<bool>,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| AppError::Other(e.to_string()))?
}

fn config_dir(app: &AppHandle) -> Result<PathBuf> {
    app.path().app_config_dir().map_err(|e| AppError::Other(e.to_string()))
}

fn flatpak_data() -> Result<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok_or_else(|| AppError::Other("Your home folder couldn't be found.".into()))?;
    Ok(instances::profiles::flatpak_data(&PathBuf::from(home)))
}

/// Which saved account this window uses: its own choice if it made one and the account still exists,
/// otherwise the one remembered in settings.
fn pick_active(saved: &Settings, chosen: Option<u64>) -> Option<SavedAccount> {
    chosen.and_then(|id| saved.accounts.iter().find(|a| a.id == id)).or_else(|| saved.active()).cloned()
}

fn active_account(app: &AppHandle) -> Result<Option<SavedAccount>> {
    let saved = settings::load(&config_dir(app)?);
    let state = app.state::<AppState>();
    let mut chosen = state.active.lock().unwrap();
    let account = pick_active(&saved, *chosen);
    // Pin the first answer. Otherwise a window that never switched would follow whatever
    // another Vodka window last saved, and start acting as that window's account.
    if chosen.is_none() {
        *chosen = account.as_ref().map(|a| a.id);
    }
    Ok(account)
}

async fn active_cookie(app: &AppHandle) -> Result<(SavedAccount, String)> {
    let account = active_account(app)?.ok_or(AppError::NotSignedIn)?;
    let id = account.id;
    let cookie = blocking(move || accounts::load_session(id)).await?.ok_or(AppError::NotSignedIn)?;
    Ok((account, cookie))
}

/// Phase 1 stored one session without an account id. Move it under its account.
async fn migrate_legacy_session(app: &AppHandle, api: &roblox_api::Client) -> Result<()> {
    let Some(cookie) = blocking(accounts::load_legacy_session).await? else { return Ok(()) };
    match api.current_user(&cookie).await {
        Ok(user) => {
            let id = user.id;
            blocking(move || accounts::store_session(id, &cookie)).await?;
            settings::update(&config_dir(app)?, |s| {
                s.upsert_active(SavedAccount { id: user.id, name: user.name, display_name: user.display_name })
            })?;
            blocking(accounts::clear_legacy_session).await
        }
        // A dead session is not worth keeping.
        Err(AppError::SessionExpired) => blocking(accounts::clear_legacy_session).await,
        // Offline or rate-limited: try again next start.
        Err(_) => Ok(()),
    }
}

#[tauri::command]
async fn mocktail_status() -> Result<MocktailStatus> {
    blocking(|| Ok(mocktail::detect::detect())).await
}

// Async on purpose: a synchronous command runs on the main thread, and building a webview window there deadlocks
// on Windows (the sign-in window stayed blank on about:blank).
#[tauri::command]
async fn begin_login(app: AppHandle) -> Result<()> {
    accounts::open_login(&app)
}

/// The active account, checked against Roblox. `None` when nobody is signed in.
#[tauri::command]
async fn current_account(app: AppHandle, state: State<'_, AppState>) -> Result<Option<User>> {
    migrate_legacy_session(&app, &state.api).await?;
    match active_cookie(&app).await {
        Ok((_, cookie)) => state.api.current_user(&cookie).await.map(Some),
        Err(AppError::NotSignedIn) => Ok(None),
        Err(e) => Err(e),
    }
}

#[tauri::command]
async fn list_accounts(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<AccountView>> {
    let saved = settings::load(&config_dir(&app)?);
    let ids: Vec<u64> = saved.accounts.iter().map(|a| a.id).collect();
    // Pictures and presence are nice to have; the list still shows without them.
    let avatars = state.api.headshots(&ids).await.unwrap_or_default();
    let presence = match active_cookie(&app).await {
        Ok((_, cookie)) => state.api.presences(&cookie, &ids).await.unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let running = instances::running_account_ids(&state.instances);
    let data = flatpak_data()?;
    let active_id = active_account(&app)?.map(|a| a.id);
    Ok(saved
        .accounts
        .iter()
        .map(|a| AccountView {
            id: a.id,
            name: a.name.clone(),
            display_name: a.display_name.clone(),
            avatar_url: avatars.get(&a.id).cloned(),
            active: active_id == Some(a.id),
            presence: presence.get(&a.id).cloned(),
            in_vodka_game: running.contains(&a.id),
            client_version: instances::profiles::client_version(&instances::profiles::profile_paths(&data, a.id)),
        })
        .collect())
}

#[tauri::command]
fn switch_account(app: AppHandle, state: State<'_, AppState>, account_id: u64) -> Result<()> {
    let dir = config_dir(&app)?;
    if !settings::load(&dir).accounts.iter().any(|a| a.id == account_id) {
        return Err(AppError::Other("That account isn't in Vodka any more.".into()));
    }
    *state.active.lock().unwrap() = Some(account_id);
    settings::update(&dir, |s| s.active_account = Some(account_id))?;
    state.api.clear_cache();
    Ok(())
}

/// Signs an account out everywhere Vodka put it: Roblox, the keyring and its Mocktail profile.
#[tauri::command]
async fn remove_account(app: AppHandle, state: State<'_, AppState>, account_id: u64) -> Result<()> {
    if instances::running_account_ids(&state.instances).contains(&account_id) {
        return Err(AppError::Other("That account is in a game. Close the game first.".into()));
    }
    if let Some(cookie) = blocking(move || accounts::load_session(account_id)).await? {
        // Best effort: the local copy is removed even if Roblox can't be reached.
        let _ = state.api.logout(&cookie).await;
    }
    blocking(move || {
        accounts::clear_session(account_id)?;
        // Chat is only turned off here; the chat account can be deleted from the Chat page first.
        chat::clear_token(account_id)?;
        let data = flatpak_data()?;
        instances::profiles::remove_tree(&instances::profiles::profile_paths(&data, account_id).root)
            .map_err(|e| AppError::Other(format!("Signed out, but the account's game profile couldn't be deleted: {e}")))
    })
    .await?;
    settings::update(&config_dir(&app)?, |s| s.remove(account_id))?;
    state.api.clear_cache();
    Ok(())
}

/// `running` games, then `recent` ones that aren't among them.
#[cfg(any(not(windows), test))]
fn running_first(running: Vec<Game>, recent: Vec<Game>) -> Vec<Game> {
    let mut games: Vec<Game> = Vec::with_capacity(running.len() + recent.len());
    for game in running.into_iter().chain(recent) {
        if !games.iter().any(|g| g.universe_id == game.universe_id) {
            games.push(game);
        }
    }
    games
}

#[tauri::command]
async fn continue_playing(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<Game>> {
    let (account, cookie) = active_cookie(&app).await?;
    let recent = state.api.continue_playing(&cookie).await?;
    // Roblox adds a game here only once you leave it (and with an outdated client not before then either), so
    // games running through Vodka go first.
    #[cfg(not(windows))]
    {
        return Ok(running_first(instances::games_of(&state.instances, account.id), recent));
    }
    #[cfg(windows)]
    {
        let _ = account;
        Ok(recent)
    }
}

#[tauri::command]
async fn favorites(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<Game>> {
    let (account, cookie) = active_cookie(&app).await?;
    state.api.favorites(&cookie, account.id).await
}

#[tauri::command]
async fn search_games(state: State<'_, AppState>, query: String) -> Result<Vec<Game>> {
    if query.chars().count() > 100 {
        return Err(AppError::Other("That search is too long.".into()));
    }
    state.api.search(&query).await
}

#[tauri::command]
async fn game_charts(state: State<'_, AppState>) -> Result<Vec<Chart>> {
    state.api.charts().await
}

/// Which server of a game to start in. Absent means "let Roblox choose".
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Target {
    /// One public server, by its id.
    #[serde(rename_all = "camelCase")]
    Server { place_id: u64, game_id: String },
    /// A private server, by its access code.
    #[serde(rename_all = "camelCase")]
    Private { access_code: String },
}

/// The launch link for a game and an optional server choice. Rejects ids that could alter the link.
fn link_for(game: &Game, target: Option<&Target>) -> Result<String> {
    match target {
        None => Ok(mocktail::launch::launch_uri(game.place_id)),
        Some(Target::Server { place_id, game_id }) if roblox_api::parse::valid_game_id(game_id) => {
            Ok(mocktail::launch::join_uri(*place_id, game_id))
        }
        Some(Target::Private { access_code }) if roblox_api::parse::valid_access_code(access_code) => {
            Ok(mocktail::launch::private_uri(game.place_id, access_code))
        }
        Some(_) => Err(AppError::Launch("that server id doesn't look right.".into())),
    }
}

/// Checks Mocktail is there and works out who is playing (the active account unless one is named) with which options.
async fn prepare_launch(app: &AppHandle, account_id: Option<u64>) -> Result<(SavedAccount, Vec<(&'static str, String)>, bool)> {
    let status = blocking(|| Ok(mocktail::detect::detect())).await?;
    if !status.flatpak_available {
        return Err(AppError::FlatpakMissing);
    }
    if let Some(reason) = status.flatpak_error {
        return Err(AppError::FlatpakFailed(reason));
    }
    if !status.installed {
        return Err(AppError::MocktailMissing);
    }
    let saved = settings::load(&config_dir(app)?);
    let account = match account_id {
        Some(id) => saved.accounts.iter().find(|a| a.id == id).cloned(),
        None => active_account(app)?,
    }
    .ok_or(AppError::NotSignedIn)?;
    let options = tweaks::modernize(tweaks::effective(&saved.defaults, saved.account_options.get(&account.id)));
    // Saved options were validated when they were saved; check again in case the file was edited by hand.
    let options = tweaks::validate(&options).map_err(AppError::Launch)?;
    Ok((account, tweaks::to_env(&options), options.auto_rejoin == Some(true)))
}

/// Starts a game as the active account, or as `account_id`, optionally in a chosen server.
#[tauri::command]
async fn launch_game(
    app: AppHandle,
    state: State<'_, AppState>,
    game: Game,
    account_id: Option<u64>,
    target: Option<Target>,
) -> Result<u32> {
    let uri = link_for(&game, target.as_ref())?;
    let (account, env, auto_rejoin) = prepare_launch(&app, account_id).await?;
    instances::launch(app, state.instances.clone(), account, game, uri, env, auto_rejoin).await
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Regrouped {
    /// How many games were sent to the server.
    moved: usize,
    playing: u32,
    max_players: u32,
}

/// Moves every account this window is running in one game into the same quiet public server.
/// Each of those games is restarted to get there, since a running game can't be redirected from outside.
#[tauri::command]
async fn regroup(state: State<'_, AppState>, universe_id: u64) -> Result<Regrouped> {
    let manager = state.instances.clone();
    let running = blocking(move || Ok(instances::list(&manager))).await?;
    let group: Vec<_> = running.into_iter().filter(|i| i.game.universe_id == universe_id).collect();
    let Some(first) = group.first() else {
        return Err(AppError::Other("None of your accounts is in that game any more.".into()));
    };
    let place_id = first.game.place_id;
    let servers = state.api.public_servers(place_id).await?;
    let server = roblox_api::parse::server_for_group(&servers, group.len() as u32)
        .ok_or_else(|| AppError::Other("Roblox listed no public server with room for that game right now.".into()))?;
    let uri = mocktail::launch::join_uri(place_id, &server.id);
    let mut moved = 0;
    for inst in &group {
        let manager = state.instances.clone();
        let (id, uri) = (inst.id, uri.clone());
        if blocking(move || instances::restart_into(&manager, id, uri)).await.is_ok() {
            moved += 1;
        }
        // One at a time: signing several accounts in at the same instant makes Roblox's
        // sign-in service refuse some of them.
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    }
    Ok(Regrouped { moved, playing: server.playing, max_players: server.max_players })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerLists {
    public: Vec<roblox_api::Server>,
    private: Vec<roblox_api::PrivateServer>,
    /// Why the private list is empty when that is due to an error rather than there being none.
    private_error: Option<String>,
}

/// Servers of a game: public ones with room (emptiest first) and private ones the active account can join.
#[tauri::command]
async fn list_servers(app: AppHandle, state: State<'_, AppState>, place_id: u64) -> Result<ServerLists> {
    let public = state.api.public_servers(place_id).await?;
    let (private, private_error) = match active_cookie(&app).await {
        Ok((_, cookie)) => match state.api.private_servers(&cookie, place_id).await {
            Ok(list) => (list, None),
            Err(e) => (vec![], Some(e.to_string())),
        },
        Err(e) => (vec![], Some(e.to_string())),
    };
    Ok(ServerLists { public, private, private_error })
}

/// Where a friend is right now, as something several accounts can then be sent to.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FriendLocation {
    game: Game,
    place_id: u64,
    game_id: String,
}

async fn locate_friend(app: &AppHandle, api: &roblox_api::Client, user_id: u64) -> Result<FriendLocation> {
    let (_, cookie) = active_cookie(app).await?;
    let presence = api.presences(&cookie, &[user_id]).await?.remove(&user_id);
    let mut presence = presence.ok_or_else(|| AppError::Other("Roblox didn't say where that friend is.".into()))?;
    if presence.join_target().is_none() {
        if let Some(own) = own_presence(app, api, user_id).await {
            presence = own;
        }
    }
    let Some((place_id, game_id)) = presence.join_target() else {
        return Err(AppError::Other(match presence.kind {
            "in_game" => "That friend's game can't be joined: their privacy settings hide the server.".into(),
            _ => "That friend isn't in a game any more.".into(),
        }));
    };
    let name = presence.location.clone().unwrap_or_else(|| "a friend's game".into());
    let game = api.game_for(presence.universe_id.unwrap_or(0), presence.root_place_id.unwrap_or(place_id), &name).await;
    Ok(FriendLocation { game, place_id, game_id: game_id.to_owned() })
}

/// Looks up a friend's server so the UI can send one or several accounts there with `launch_game`.
#[tauri::command]
async fn friend_location(app: AppHandle, state: State<'_, AppState>, user_id: u64) -> Result<FriendLocation> {
    locate_friend(&app, &state.api, user_id).await
}

/// Where one of Vodka's own accounts is, asked with that account's own session.
/// An account can always see its own server, even with "who can join me" turned off,
/// so this lets your accounts join each other.
async fn own_presence(app: &AppHandle, api: &roblox_api::Client, account_id: u64) -> Option<Presence> {
    let saved = settings::load(&config_dir(app).ok()?);
    saved.accounts.iter().find(|a| a.id == account_id)?;
    let cookie = blocking(move || accounts::load_session(account_id)).await.ok()??;
    api.presences(&cookie, &[account_id]).await.ok()?.remove(&account_id)
}

#[tauri::command]
async fn list_friends(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<Person>> {
    let (account, cookie) = active_cookie(&app).await?;
    let mut friends = state.api.friends(&cookie, account.id).await?;
    let mine: Vec<u64> = settings::load(&config_dir(&app)?).accounts.iter().map(|a| a.id).collect();
    for friend in friends.iter_mut().filter(|f| mine.contains(&f.id) && f.presence.join_target().is_none()) {
        if let Some(own) = own_presence(&app, &state.api, friend.id).await {
            if own.join_target().is_some() {
                friend.presence = own;
            }
        }
    }
    Ok(friends)
}

#[tauri::command]
async fn list_friend_requests(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<Person>> {
    state.api.friend_requests(&active_cookie(&app).await?.1).await
}

#[tauri::command]
async fn answer_friend_request(app: AppHandle, state: State<'_, AppState>, user_id: u64, accept: bool) -> Result<()> {
    state.api.answer_friend_request(&active_cookie(&app).await?.1, user_id, accept).await
}

/// Joins the server a friend is on as the active account. Their presence is read fresh,
/// so a friend who just left is reported instead of joined.
#[tauri::command]
async fn join_friend(app: AppHandle, state: State<'_, AppState>, user_id: u64) -> Result<u32> {
    let (account, env, auto_rejoin) = prepare_launch(&app, None).await?;
    let at = locate_friend(&app, &state.api, user_id).await?;
    let uri = mocktail::launch::join_uri(at.place_id, &at.game_id);
    instances::launch(app, state.instances.clone(), account, at.game, uri, env, auto_rejoin).await
}

/// Players can switch games inside Roblox without Vodka knowing. This asks Roblox where each
/// playing account really is and corrects the game shown for it. Returns whether anything changed.
#[tauri::command]
async fn refresh_instance_games(app: AppHandle, state: State<'_, AppState>) -> Result<bool> {
    let mut changed = false;
    // With an outdated client Roblox doesn't say where the account is, but Mocktail's log does.
    #[cfg(not(windows))]
    for (instance_id, local, shown_place, shown_universe) in instances::locally_tracked(&state.instances) {
        let Some(place) = local.filter(|&p| p != shown_place) else { continue };
        let Ok(universe) = state.api.place_universe(place).await else { continue };
        // A teleport to another place of the same game.
        if universe == shown_universe {
            continue;
        }
        let game = state.api.game_for(universe, place, "A game").await;
        instances::set_game(&state.instances, instance_id, game);
        changed = true;
    }
    for (instance_id, account_id, universe_id) in instances::running_games(&state.instances) {
        let Some(here) = own_presence(&app, &state.api, account_id).await else { continue };
        // Out of the game for two checks in a row, with auto-rejoin on: bring the account back.
        if instances::note_presence(&state.instances, instance_id, here.kind == "in_game") {
            let manager = state.instances.clone();
            let _ = blocking(move || instances::stop_for_rejoin(&manager, instance_id)).await;
            changed = true;
            continue;
        }
        let (Some(now_universe), Some(place)) = (here.universe_id, here.root_place_id.or(here.place_id)) else { continue };
        if here.kind != "in_game" || now_universe == universe_id {
            continue;
        }
        let name = here.location.clone().unwrap_or_else(|| "A game".into());
        let game = state.api.game_for(now_universe, place, &name).await;
        instances::set_game(&state.instances, instance_id, game);
        changed = true;
    }
    #[cfg(windows)]
    for name in instances::take_over_memory(&state.instances) {
        let _ = tauri::Emitter::emit(
            &app,
            "instances://error",
            AppError::Other(format!("Vodka closed {name}: it went over its memory safety limit. Raise or turn off the limit in Settings.")),
        );
    }
    #[cfg(windows)]
    for name in instances::take_given_up(&state.instances) {
        let _ = tauri::Emitter::emit(
            &app,
            "instances://error",
            AppError::Other(format!(
                "{name} didn't start: Roblox never showed this account in a game. If Roblox showed an error window, it says why."
            )),
        );
    }
    // On Windows, presence is also how a game's start and end are noticed, so always refresh the list.
    Ok(changed || cfg!(windows))
}

/// Whether the active account favorited and rated a game.
/// Opens a game's servers section on roblox.com inside Vodka, signed in, to make a private server there.
#[tauri::command]
async fn open_private_server_page(app: AppHandle, place_id: u64, name: String) -> Result<()> {
    let (_, cookie) = active_cookie(&app).await?;
    let url = tauri::Url::parse(&format!("https://www.roblox.com/games/{place_id}#!/game-instances")).map_err(|_| AppError::BlockedUrl)?;
    let title: String = format!("Private server · {name}").chars().take(80).collect();
    accounts::open_roblox_page(&app, &cookie, url, &title, false, None).map(|_| ())
}

/// Someone's profile. Works signed out too; signed in it also says what they're doing.
#[tauri::command]
async fn user_profile(app: AppHandle, state: State<'_, AppState>, user_id: u64) -> Result<roblox_api::Profile> {
    let cookie = active_cookie(&app).await.ok().map(|(_, c)| c);
    state.api.profile(cookie.as_deref(), user_id).await
}

#[tauri::command]
async fn user_friends(app: AppHandle, state: State<'_, AppState>, user_id: u64) -> Result<Vec<Person>> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.friends(&cookie, user_id).await
}

#[tauri::command]
async fn user_favorites(app: AppHandle, state: State<'_, AppState>, user_id: u64) -> Result<Vec<Game>> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.favorites(&cookie, user_id).await
}

#[tauri::command]
async fn user_games(state: State<'_, AppState>, user_id: u64) -> Result<Vec<Game>> {
    state.api.created_games(user_id).await
}

#[tauri::command]
async fn user_groups(state: State<'_, AppState>, user_id: u64) -> Result<Vec<roblox_api::UserGroup>> {
    state.api.user_groups(user_id).await
}

#[tauri::command]
async fn roblox_group(app: AppHandle, state: State<'_, AppState>, group_id: u64) -> Result<roblox_api::GroupInfo> {
    match active_cookie(&app).await {
        Ok((account, cookie)) => state.api.group(Some(&cookie), Some(account.id), group_id).await,
        Err(AppError::NotSignedIn) => state.api.group(None, None, group_id).await,
        Err(e) => Err(e),
    }
}

/// Joins a group. Roblox usually asks a group join to pass its human check first, which runs inside its own web
/// page; then Vodka lets that page do the join in a hidden, signed-in window and watches your memberships. The
/// window only shows if Roblox wants a visible puzzle solved.
#[tauri::command]
async fn join_roblox_group(app: AppHandle, state: State<'_, AppState>, group_id: u64, name: String) -> Result<roblox_api::GroupInfo> {
    let (account, cookie) = active_cookie(&app).await?;
    match state.api.join_group(&cookie, group_id).await {
        Ok(()) => return state.api.group(Some(&cookie), Some(account.id), group_id).await,
        Err(AppError::Other(m)) if m == roblox_api::NEEDS_CAPTCHA => {}
        Err(e) => {
            eprintln!("[group] join {group_id} failed: {e}");
            return Err(e);
        }
    }
    let url = tauri::Url::parse(&format!("https://www.roblox.com/communities/{group_id}")).map_err(|_| AppError::BlockedUrl)?;
    let title: String = format!("Join {name}").chars().take(80).collect();
    let window = accounts::open_roblox_page(&app, &cookie, url, &title, true, Some(accounts::JOIN_GROUP_SCRIPT))?;
    let started = std::time::Instant::now();
    let mut shown = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        // Closed by the person: stop waiting.
        if app.get_webview_window(accounts::ROBLOX_PAGE_WINDOW).is_none() {
            break;
        }
        state.api.clear_cache();
        if let Ok(info) = state.api.group(Some(&cookie), Some(account.id), group_id).await
            && info.my_role.is_some()
        {
            let _ = window.close();
            return Ok(info);
        }
        // Still not in after a while: Roblox wants a puzzle solved (or the group approves members). Show the page.
        if !shown && started.elapsed() > std::time::Duration::from_secs(12) {
            let _ = window.show();
            let _ = window.set_focus();
            shown = true;
        }
        if started.elapsed() > std::time::Duration::from_secs(180) {
            let _ = window.close();
            break;
        }
    }
    state.api.group(Some(&cookie), Some(account.id), group_id).await
}

/// Opens the group's page on roblox.com inside Vodka, signed in, to finish a join that needs a captcha.
#[tauri::command]
async fn open_group_page(app: AppHandle, group_id: u64, name: String) -> Result<()> {
    let (_, cookie) = active_cookie(&app).await?;
    let url = tauri::Url::parse(&format!("https://www.roblox.com/communities/{group_id}")).map_err(|_| AppError::BlockedUrl)?;
    let title: String = format!("Join {name}").chars().take(80).collect();
    accounts::open_roblox_page(&app, &cookie, url, &title, false, None).map(|_| ())
}

#[tauri::command]
async fn private_server_offer(app: AppHandle, state: State<'_, AppState>, universe_id: u64) -> Result<roblox_api::ServerOffer> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.server_offer(&cookie, universe_id).await
}

/// Buys a private server. `agreed_price` is the monthly price the person confirmed in Vodka's dialog.
#[tauri::command]
async fn create_private_server(
    app: AppHandle,
    state: State<'_, AppState>,
    universe_id: u64,
    name: String,
    agreed_price: u64,
    friends_allowed: bool,
) -> Result<Option<String>> {
    let name: String = name.trim().chars().take(50).collect();
    if name.is_empty() {
        return Err(AppError::Other("Give the server a name first.".into()));
    }
    let (_, cookie) = active_cookie(&app).await?;
    let created = match state.api.create_private_server(&cookie, universe_id, &name, agreed_price, &purchase_key()?).await {
        Ok(id) => id,
        Err(e) => {
            eprintln!("[private-server] create for universe {universe_id} at {agreed_price} Robux failed: {e}");
            return Err(e);
        }
    };
    state.api.clear_cache();
    // The server exists either way; a failed friends setting is reported back as a note, not as a failure.
    let note = match (friends_allowed, created) {
        (false, _) => None,
        (true, Some(id)) => state.api.set_server_friends(&cookie, id, true).await.err().map(|e| e.to_string()),
        (true, None) => Some("Roblox didn't say which server it made, so friends can't join yet. Turn it on under \"Yours\".".into()),
    };
    Ok(note)
}

#[tauri::command]
async fn owned_servers(app: AppHandle, state: State<'_, AppState>, universe_id: u64) -> Result<Vec<roblox_api::OwnedServer>> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.owned_servers(&cookie, universe_id).await
}

#[tauri::command]
async fn set_server_active(app: AppHandle, state: State<'_, AppState>, server_id: u64, active: bool) -> Result<()> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.set_server_active(&cookie, server_id, active).await
}

#[tauri::command]
async fn set_server_friends(app: AppHandle, state: State<'_, AppState>, server_id: u64, allowed: bool) -> Result<()> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.set_server_friends(&cookie, server_id, allowed).await
}

#[tauri::command]
async fn server_invite_link(app: AppHandle, state: State<'_, AppState>, server_id: u64) -> Result<String> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.server_invite_link(&cookie, server_id).await
}

#[tauri::command]
async fn game_details(state: State<'_, AppState>, universe_id: u64) -> Result<roblox_api::GameDetails> {
    state.api.game_details(universe_id).await
}

#[tauri::command]
async fn game_standing(app: AppHandle, state: State<'_, AppState>, universe_id: u64) -> Result<GameStanding> {
    state.api.game_standing(&active_cookie(&app).await?.1, universe_id).await
}

#[tauri::command]
async fn set_favorite(app: AppHandle, state: State<'_, AppState>, universe_id: u64, favorited: bool) -> Result<GameStanding> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.set_favorite(&cookie, universe_id, favorited).await?;
    state.api.game_standing(&cookie, universe_id).await
}

#[tauri::command]
async fn set_vote(app: AppHandle, state: State<'_, AppState>, universe_id: u64, like: bool) -> Result<GameStanding> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.set_vote(&cookie, universe_id, like).await?;
    state.api.game_standing(&cookie, universe_id).await
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AvatarView {
    picture_url: Option<String>,
    outfits: Vec<Outfit>,
}

/// The active account's current look and saved outfits.
#[tauri::command]
async fn avatar(app: AppHandle, state: State<'_, AppState>) -> Result<AvatarView> {
    let (account, cookie) = active_cookie(&app).await?;
    let outfits = state.api.outfits(&cookie, account.id).await?;
    let picture_url = state.api.avatar_picture(account.id).await.unwrap_or(None);
    Ok(AvatarView { picture_url, outfits })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemPage {
    items: Vec<Item>,
    next: Option<String>,
}

/// Which of the account's own items a tab of the avatar editor lists: its key and Roblox's type names.
const INVENTORY_TABS: [(&str, &str); 6] = [
    ("accessories", "Hat,HairAccessory,FaceAccessory,NeckAccessory,ShoulderAccessory,FrontAccessory,BackAccessory,WaistAccessory"),
    ("shirts", "Shirt"),
    ("pants", "Pants"),
    ("tshirts", "TShirt"),
    ("faces", "Face"),
    ("gear", "Gear"),
];

/// What the active account is wearing right now.
#[tauri::command]
async fn avatar_wearing(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<Item>> {
    let (_, cookie) = active_cookie(&app).await?;
    Ok(state.api.wearing(&cookie).await?.0)
}

/// One page of the active account's own items in an editor tab.
#[tauri::command]
async fn avatar_inventory(app: AppHandle, state: State<'_, AppState>, tab: String, cursor: Option<String>) -> Result<ItemPage> {
    let types = INVENTORY_TABS.iter().find(|(key, _)| *key == tab).map(|(_, types)| *types);
    let types = types.ok_or_else(|| AppError::Other("Vodka doesn't know that kind of item.".into()))?;
    let (account, cookie) = active_cookie(&app).await?;
    let (items, next) = state.api.inventory(&cookie, account.id, types, cursor.as_deref()).await?;
    Ok(ItemPage { items, next })
}

/// Makes the active account wear exactly these items. Returns the ids Roblox refused.
#[tauri::command]
async fn avatar_set_items(app: AppHandle, state: State<'_, AppState>, asset_ids: Vec<u64>) -> Result<Vec<u64>> {
    if asset_ids.len() > 80 {
        return Err(AppError::Other("That's more items than an avatar can wear.".into()));
    }
    let mut ids = asset_ids;
    ids.retain(|id| *id > 0);
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(*id));
    let (_, cookie) = active_cookie(&app).await?;
    state.api.set_wearing(&cookie, &ids).await
}

/// Roblox's "Advanced" box: wear exactly these accessories (up to ten), by item id.
#[tauri::command]
async fn avatar_set_accessories(app: AppHandle, state: State<'_, AppState>, asset_ids: Vec<u64>) -> Result<Vec<u64>> {
    if asset_ids.len() > roblox_api::parse::MAX_ADVANCED_ACCESSORIES {
        return Err(AppError::Other(format!("Roblox allows up to {} accessories this way.", roblox_api::parse::MAX_ADVANCED_ACCESSORIES)));
    }
    let (_, cookie) = active_cookie(&app).await?;
    state.api.set_accessories(&cookie, &asset_ids).await
}

/// Saves the active account's current look as a new outfit.
#[tauri::command]
async fn avatar_save_outfit(app: AppHandle, state: State<'_, AppState>, name: String) -> Result<()> {
    let name = name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 25 {
        return Err(AppError::Other("Give the outfit a name of 1 to 25 characters.".into()));
    }
    let (_, cookie) = active_cookie(&app).await?;
    state.api.save_outfit(&cookie, &name).await
}

/// Searches the avatar catalog. Works signed out.
#[tauri::command]
async fn catalog_search(state: State<'_, AppState>, keyword: String, category: u32, sort: u32, cursor: Option<String>) -> Result<ItemPage> {
    if keyword.chars().count() > 100 {
        return Err(AppError::Other("That search is too long.".into()));
    }
    if ![1, 3, 4, 11, 12].contains(&category) || sort > 5 {
        return Err(AppError::Other("Vodka doesn't know that catalog filter.".into()));
    }
    let (items, next) = state.api.catalog(&keyword, category, sort, cursor.as_deref()).await?;
    Ok(ItemPage { items, next })
}

/// The active account's Robux balance.
#[tauri::command]
async fn robux_balance(app: AppHandle, state: State<'_, AppState>) -> Result<u64> {
    let (account, cookie) = active_cookie(&app).await?;
    state.api.robux(&cookie, account.id).await
}

/// What buying an item would involve for the active account: price, balance, whether it's possible. Changes nothing.
#[tauri::command]
async fn item_offer(app: AppHandle, state: State<'_, AppState>, asset_id: u64) -> Result<roblox_api::Offer> {
    let (account, cookie) = active_cookie(&app).await?;
    state.api.offer(&cookie, account.id, asset_id).await
}

/// A random identifier Roblox uses to make sure a retried purchase isn't charged twice.
fn purchase_key() -> Result<String> {
    use std::hash::{BuildHasher, Hasher};
    // Each `RandomState` is seeded from the operating system's random source, on every platform.
    let mut bytes = [0u8; 16];
    for half in bytes.chunks_mut(8) {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        half.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]))
}

/// Buys an item for the active account with its Robux, at exactly the price the user confirmed.
/// Returns the offer afterwards (now owned, new balance).
#[tauri::command]
async fn buy_item(app: AppHandle, state: State<'_, AppState>, asset_id: u64, agreed_price: u64) -> Result<roblox_api::Offer> {
    let (account, cookie) = active_cookie(&app).await?;
    state.api.buy(&cookie, account.id, asset_id, agreed_price, &purchase_key()?).await?;
    state.api.clear_cache();
    state.api.offer(&cookie, account.id, asset_id).await
}

/// Profile pictures for any Roblox users (public data), keyed by user id.
#[tauri::command]
async fn headshots(state: State<'_, AppState>, user_ids: Vec<u64>) -> Result<std::collections::HashMap<u64, String>> {
    if user_ids.len() > 200 {
        return Err(AppError::Other("That's too many pictures to ask for at once.".into()));
    }
    state.api.headshots(&user_ids).await
}

#[tauri::command]
async fn avatar_picture(app: AppHandle, state: State<'_, AppState>) -> Result<Option<String>> {
    let account = active_account(&app)?.ok_or(AppError::NotSignedIn)?;
    state.api.avatar_picture(account.id).await
}

/// Puts one of the active account's saved outfits on. Returns the parts Roblox refused.
#[tauri::command]
async fn wear_outfit(app: AppHandle, state: State<'_, AppState>, outfit_id: u64) -> Result<Vec<String>> {
    let (_, cookie) = active_cookie(&app).await?;
    state.api.wear_outfit(&cookie, outfit_id).await
}

#[tauri::command]
async fn list_instances(state: State<'_, AppState>) -> Result<Vec<InstanceView>> {
    let manager = state.instances.clone();
    blocking(move || Ok(instances::list(&manager))).await
}

#[tauri::command]
async fn stop_instance(state: State<'_, AppState>, id: u32, restart: bool) -> Result<()> {
    let manager = state.instances.clone();
    blocking(move || instances::stop(&manager, id, restart)).await
}

/// Checks one FFlag and returns it as it will be saved.
#[tauri::command]
fn check_fflag(name: String, value: String) -> Result<(String, String)> {
    tweaks::normalize_flag(&name, &value).map_err(AppError::Other)
}

/// Saves launch options for every account (`account_id` empty) or for one account.
/// For an account, `options` empty removes its overrides.
#[tauri::command]
fn save_launch_options(app: AppHandle, account_id: Option<u64>, options: Option<LaunchOptions>) -> Result<Settings> {
    let options = options.map(|o| tweaks::validate(&o)).transpose().map_err(AppError::Other)?;
    settings::update(&config_dir(&app)?, |s| match (account_id, options) {
        (None, options) => s.defaults = options.unwrap_or_default(),
        (Some(id), Some(options)) => {
            s.account_options.insert(id, options);
        }
        (Some(id), None) => {
            s.account_options.remove(&id);
        }
    })
}

#[cfg(not(windows))]
fn rollback_env(profile: &instances::profiles::ProfilePaths) -> Vec<(&'static str, PathBuf)> {
    vec![("MOCKTAIL_DATA_ROOT", profile.data.clone()), ("MOCKTAIL_CACHE_ROOT", profile.cache.clone()), ("MOCKTAIL_STATE_ROOT", profile.state.clone())]
}

#[cfg(windows)]
fn rollback_env(_: &instances::profiles::ProfilePaths) -> Vec<(&'static str, PathBuf)> {
    vec![]
}

/// Puts an account's profile back on its previous Roblox client, using Mocktail's own updater,
/// and holds updates for that account so the next launch doesn't undo it.
#[tauri::command]
async fn rollback_client(app: AppHandle, state: State<'_, AppState>, account_id: u64) -> Result<Settings> {
    if instances::running_account_ids(&state.instances).contains(&account_id) {
        return Err(AppError::Other("That account is in a game. Close the game first.".into()));
    }
    let profile = instances::profiles::profile_paths(&flatpak_data()?, account_id);
    if cfg!(windows) {
        return Err(AppError::Other("Rolling back the client is a Mocktail feature and isn't available on Windows.".into()));
    }
    if instances::profiles::client_version(&profile).is_none() {
        return Err(AppError::Other("This account hasn't played yet, so there is nothing to roll back.".into()));
    }
    let output = host::async_command("flatpak")
        .args(["run", "--command=/app/lib/mocktail/mocktail_updater", mocktail::detect::APP_ID, "rollback"])
        .envs(rollback_env(&profile))
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { AppError::FlatpakMissing } else { AppError::Other(format!("Could not run Mocktail's updater: {e}")) }
        })?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        let reason = reason.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("F:")).unwrap_or("no reason given");
        return Err(AppError::Other(format!("Mocktail couldn't roll back: {}", reason.trim())));
    }
    settings::update(&config_dir(&app)?, |s| {
        s.account_options.entry(account_id).or_default().hold_updates = Some(true);
    })
}

/// The active account and its chat sign-in, or `ChatSignedOut` when chat isn't turned on for it.
async fn chat_session(app: &AppHandle) -> Result<(SavedAccount, String)> {
    let account = active_account(app)?.ok_or(AppError::NotSignedIn)?;
    let id = account.id;
    let token = blocking(move || chat::load_token(id)).await?.ok_or(AppError::ChatSignedOut)?;
    Ok((account, token))
}

/// Runs a signed-in chat action. A sign-in the server no longer accepts is forgotten locally.
async fn chat_call(app: &AppHandle, state: &AppState, action: &str, body: serde_json::Value) -> Result<serde_json::Value> {
    let (account, token) = chat_session(app).await?;
    match state.chat.call(Some(&token), body, action).await {
        Err(AppError::ChatSignedOut) => {
            let id = account.id;
            let _ = blocking(move || chat::clear_token(id)).await;
            Err(AppError::ChatSignedOut)
        }
        other => other,
    }
}

/// Whether chat is turned on for the active account on this computer.
#[tauri::command]
async fn chat_enabled(app: AppHandle) -> Result<bool> {
    match chat_session(&app).await {
        Ok(_) => Ok(true),
        Err(AppError::ChatSignedOut) | Err(AppError::NotSignedIn) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Asks the chat server for the phrase to put in the Roblox profile.
#[tauri::command]
async fn chat_start_verify(app: AppHandle, state: State<'_, AppState>) -> Result<serde_json::Value> {
    let account = active_account(&app)?.ok_or(AppError::NotSignedIn)?;
    state.chat.call(None, serde_json::json!({ "robloxId": account.id }), "start_verify").await
}

/// Asks the chat server to look for the phrase; on success the chat sign-in goes into the keyring.
#[tauri::command]
async fn chat_finish_verify(app: AppHandle, state: State<'_, AppState>) -> Result<serde_json::Value> {
    let account = active_account(&app)?.ok_or(AppError::NotSignedIn)?;
    let mut answer = state.chat.call(None, serde_json::json!({ "robloxId": account.id }), "finish_verify").await?;
    let token = answer.get("token").and_then(|t| t.as_str()).unwrap_or_default().to_owned();
    let id = account.id;
    blocking(move || chat::store_token(id, &token)).await?;
    // The sign-in stays in the backend; the UI only needs to know who it is.
    if let Some(map) = answer.as_object_mut() {
        map.remove("token");
    }
    Ok(answer)
}

#[tauri::command]
async fn chat_sync(app: AppHandle, state: State<'_, AppState>, since: u64) -> Result<serde_json::Value> {
    chat_call(&app, &state, "sync", serde_json::json!({ "since": since })).await
}

#[tauri::command]
async fn chat_add_contact(app: AppHandle, state: State<'_, AppState>, code: String) -> Result<serde_json::Value> {
    chat_call(&app, &state, "add_contact", serde_json::json!({ "code": code })).await
}

#[tauri::command]
async fn chat_remove_contact(app: AppHandle, state: State<'_, AppState>, user_id: u64) -> Result<serde_json::Value> {
    chat_call(&app, &state, "remove_contact", serde_json::json!({ "robloxId": user_id })).await
}

#[tauri::command]
async fn chat_block(app: AppHandle, state: State<'_, AppState>, user_id: u64, blocked: bool) -> Result<serde_json::Value> {
    chat_call(&app, &state, if blocked { "block" } else { "unblock" }, serde_json::json!({ "robloxId": user_id })).await
}

#[tauri::command]
async fn chat_report(app: AppHandle, state: State<'_, AppState>, user_id: u64, reason: String) -> Result<serde_json::Value> {
    chat_call(&app, &state, "report", serde_json::json!({ "robloxId": user_id, "reason": reason })).await
}

#[tauri::command]
async fn chat_send(app: AppHandle, state: State<'_, AppState>, to: u64, body: String) -> Result<serde_json::Value> {
    chat_call(&app, &state, "send", serde_json::json!({ "to": to, "kind": "text", "body": body })).await
}

/// The game the active account is playing through Vodka, as an invite: with its exact server when Roblox shares it.
async fn my_game_invite(app: &AppHandle, state: &AppState) -> Result<serde_json::Value> {
    let account = active_account(app)?.ok_or(AppError::NotSignedIn)?;
    let manager = state.instances.clone();
    let running = blocking(move || Ok(instances::list(&manager))).await?;
    let mine = running
        .into_iter()
        .find(|i| i.account_id == account.id)
        .ok_or_else(|| AppError::Chat("Start a game first, then invite people to it.".into()))?;
    let here = own_presence(app, &state.api, account.id).await;
    let server = here.as_ref().and_then(|p| p.join_target());
    Ok(serde_json::json!({
        "game": mine.game,
        "placeId": server.map(|(place, _)| place).unwrap_or(mine.game.place_id),
        "gameId": server.map(|(_, id)| id),
    }))
}

/// Invites one contact to the game the active account is playing.
#[tauri::command]
async fn chat_invite(app: AppHandle, state: State<'_, AppState>, to: u64) -> Result<serde_json::Value> {
    let payload = my_game_invite(&app, &state).await?;
    chat_call(&app, &state, "send", serde_json::json!({ "to": to, "kind": "invite", "body": "", "payload": payload })).await
}

/// Runs a party action for the active account. "launch" calls the whole party into the game being played.
#[tauri::command]
async fn party(app: AppHandle, state: State<'_, AppState>, action: String, args: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let mut body = args.filter(|a| a.is_object()).unwrap_or_else(|| serde_json::json!({}));
    if action == "launch" {
        body = serde_json::json!({ "payload": my_game_invite(&app, &state).await? });
    }
    let (account, token) = chat_session(&app).await?;
    match state.chat.party(&token, body, &action).await {
        Err(AppError::ChatSignedOut) => {
            let id = account.id;
            let _ = blocking(move || chat::clear_token(id)).await;
            Err(AppError::ChatSignedOut)
        }
        other => other,
    }
}

/// Turns chat off on this computer for the active account. The chat account itself stays.
#[tauri::command]
async fn chat_sign_out(app: AppHandle, state: State<'_, AppState>) -> Result<()> {
    let account = active_account(&app)?.ok_or(AppError::NotSignedIn)?;
    let _ = chat_call(&app, &state, "sign_out", serde_json::json!({})).await;
    let id = account.id;
    blocking(move || chat::clear_token(id)).await
}

/// Deletes the active account's chat account on the server: contacts, messages, everything.
#[tauri::command]
async fn chat_delete_account(app: AppHandle, state: State<'_, AppState>) -> Result<()> {
    let account = active_account(&app)?.ok_or(AppError::NotSignedIn)?;
    chat_call(&app, &state, "delete_account", serde_json::json!({})).await?;
    let id = account.id;
    blocking(move || chat::clear_token(id)).await
}

#[tauri::command]
fn get_settings(app: AppHandle) -> Result<Settings> {
    Ok(settings::load(&config_dir(&app)?))
}

#[tauri::command]
fn set_flags(app: AppHandle, flags: Flags) -> Result<Settings> {
    settings::update(&config_dir(&app)?, |s| {
        if let Some(v) = flags.onboarded {
            s.onboarded = v;
        }
        if let Some(v) = flags.multi_instance_accepted {
            s.multi_instance_accepted = v;
        }
    })
    .inspect(|s| {
        #[cfg(windows)]
        if flags.multi_instance_accepted.is_some() {
            instances::set_multi_instance(&app.state::<AppState>().instances, s.multi_instance_accepted);
        }
        #[cfg(not(windows))]
        let _ = s;
    })
}

// ---------------------------------------------------------------------------------------------
// Luduvo

#[tauri::command]
async fn luduvo_status() -> Result<luduvo::Status> {
    blocking(|| Ok(luduvo::detect())).await
}

/// The signed-in Luduvo account, or `None` when nobody is signed in or the session ran out.
#[tauri::command]
async fn luduvo_account(state: State<'_, AppState>) -> Result<Option<luduvo::User>> {
    if !state.luduvo.has_session().await? {
        return Ok(None);
    }
    match state.luduvo.me().await {
        Ok(user) => Ok(Some(user)),
        Err(e) if e.to_string().contains("expired") || e.to_string().contains("not signed in") => Ok(None),
        Err(e) => Err(e),
    }
}

#[tauri::command]
async fn luduvo_sign_in(state: State<'_, AppState>) -> Result<luduvo::User> {
    state.luduvo.sign_in().await
}

#[tauri::command]
fn luduvo_cancel_sign_in(state: State<'_, AppState>) {
    state.luduvo.cancel_sign_in();
}

#[tauri::command]
async fn luduvo_sign_out(state: State<'_, AppState>) -> Result<()> {
    state.luduvo.sign_out().await
}

#[tauri::command]
async fn luduvo_discover(state: State<'_, AppState>) -> Result<Vec<luduvo::Shelf>> {
    state.luduvo.discover().await
}

#[tauri::command]
async fn luduvo_search(state: State<'_, AppState>, query: String) -> Result<Vec<luduvo::Place>> {
    state.luduvo.search(&query).await
}

#[tauri::command]
async fn luduvo_recent(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<luduvo::Place>> {
    let list = state.luduvo.recently_played().await?;
    // Luduvo's own playtime counts from before Vodka, so it's where each game's total starts.
    if let Ok(dir) = config_dir(&app) {
        let totals: Vec<_> =
            list.iter().filter_map(|p| Some((p.id, p.title.as_str(), p.icon_url.as_deref(), p.playtime?, p.last_played))).collect();
        state.playtime.raise_all(&dir, "luduvo", &totals);
    }
    Ok(list)
}

/// Hands the launcher a join link and watches the game until it closes.
fn run_luduvo(app: &AppHandle, state: &AppState, link: &str, place_id: u64, title: String) -> Result<luduvo::Running> {
    use tauri::Emitter;
    // On Windows the launcher starts the game as its own program and exits; games already open aren't this one.
    #[cfg(windows)]
    let before = luduvo::game_pids();
    let mut child = luduvo::spawn(Some(link))?;
    let pid = child.id().unwrap_or_default();
    let started_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
    let running = luduvo::Running { place_id, title, pid, started_at, stage: "checking".into(), done: None, total: None, playing_since: None };
    *state.luduvo.running.lock().unwrap() = Some(running.clone());
    let _ = app.emit("luduvo://changed", ());
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = child.wait().await;
        #[cfg(windows)]
        let pid = follow_windows_game(&handle, pid, &before).await;
        let state = handle.state::<AppState>();
        {
            let mut slot = state.luduvo.running.lock().unwrap();
            if slot.as_ref().is_some_and(|r| r.pid == pid) {
                *slot = None;
            }
        }
        let _ = handle.emit("luduvo://changed", ());
    });
    watch_luduvo_start(app.clone(), pid, started_at);
    Ok(running)
}

/// Windows: once the launcher exits, finds the game it started (a `LuduvoGame.exe` that wasn't running before),
/// makes it the one Vodka shows and closes, and waits for it to end. Returns the pid now in the running record.
#[cfg(windows)]
async fn follow_windows_game(app: &AppHandle, launcher_pid: u32, before: &[u32]) -> u32 {
    use tauri::Emitter;
    let mut game = None;
    for _ in 0..30 {
        let fresh = tokio::task::spawn_blocking(luduvo::game_pids).await.unwrap_or_default();
        if let Some(p) = fresh.into_iter().find(|p| !before.contains(p)) {
            game = Some(p);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let Some(game) = game else { return launcher_pid };
    {
        let state = app.state::<AppState>();
        let mut slot = state.luduvo.running.lock().unwrap();
        match slot.as_mut() {
            Some(r) if r.pid == launcher_pid => {
                r.pid = game;
                r.stage = "playing".into();
                r.done = None;
                r.total = None;
                r.playing_since.get_or_insert_with(playtime::now_secs);
            }
            _ => return launcher_pid,
        }
    }
    let _ = app.emit("luduvo://changed", ());
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let alive = tokio::task::spawn_blocking(move || luduvo::is_game_process(game)).await.unwrap_or(false);
        if !alive {
            return game;
        }
    }
}

/// Follows a starting Luduvo game from its launcher log (updating, downloading content) until the launcher turns
/// into the game, so the UI can show progress instead of nothing.
fn watch_luduvo_start(app: AppHandle, pid: u32, started_at: u64) {
    use tauri::Emitter;
    tauri::async_runtime::spawn(async move {
        let since_ms = started_at.saturating_mul(1000);
        for _ in 0..(20 * 60) {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let playing = luduvo::is_game_process(pid);
            let step = if playing { None } else { luduvo::launch_step(since_ms) };
            let (stage, done, total) = match (playing, step) {
                (true, _) => ("playing".to_owned(), None, None),
                (false, Some(s)) => (s.stage.to_owned(), s.done, s.total),
                (false, None) => continue,
            };
            let state = app.state::<AppState>();
            let changed = {
                let mut slot = state.luduvo.running.lock().unwrap();
                match slot.as_mut() {
                    Some(r) if r.pid == pid => {
                        let changed = r.stage != stage || r.done != done || r.total != total;
                        if stage == "playing" && r.playing_since.is_none() {
                            r.playing_since = Some(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(started_at));
                        }
                        r.stage = stage.clone();
                        r.done = done;
                        r.total = total;
                        changed
                    }
                    // The game ended or another one started.
                    _ => return,
                }
            };
            if changed {
                let _ = app.emit("luduvo://changed", ());
            }
            if stage == "playing" {
                return;
            }
        }
    });
}

fn luduvo_ready(state: &AppState) -> Result<()> {
    if luduvo::launcher().is_none() {
        return Err(AppError::Other("Luduvo isn't installed. Install it with the command on the Luduvo page.".into()));
    }
    let busy = state.luduvo.running.lock().unwrap().clone();
    match busy {
        Some(r) => Err(AppError::Other(format!("You're already playing {}. Close it first, then press Play.", r.title))),
        None => Ok(()),
    }
}

/// Joins a Luduvo game: asks Luduvo for a seat, then starts it.
#[tauri::command]
async fn luduvo_play(app: AppHandle, state: State<'_, AppState>, place_id: u64, title: String) -> Result<luduvo::Running> {
    luduvo_ready(&state)?;
    let link = state.luduvo.join(place_id).await?;
    run_luduvo(&app, &state, &link, place_id, title)
}

/// Joins the server a friend is in.
#[tauri::command]
async fn luduvo_join_friend(app: AppHandle, state: State<'_, AppState>, user_id: u64, place_id: Option<u64>, title: String) -> Result<luduvo::Running> {
    luduvo_ready(&state)?;
    let link = state.luduvo.join_friend(user_id).await?;
    run_luduvo(&app, &state, &link, place_id.unwrap_or_default(), title)
}

#[tauri::command]
async fn luduvo_details(state: State<'_, AppState>, place_id: u64) -> Result<luduvo::PlaceDetails> {
    state.luduvo.details(place_id).await
}

#[tauri::command]
async fn luduvo_rating(state: State<'_, AppState>, place_id: u64) -> Result<luduvo::Rating> {
    state.luduvo.rating(place_id).await
}

#[tauri::command]
async fn luduvo_rate(state: State<'_, AppState>, place_id: u64, value: i64) -> Result<luduvo::Rating> {
    state.luduvo.rate(place_id, value).await
}

/// Opens a roblox.com or luduvo.com page in the person's browser (a group page, say).
#[tauri::command]
fn open_external(url: String) -> Result<()> {
    let parsed = reqwest::Url::parse(&url).map_err(|_| AppError::BlockedUrl)?;
    let host = parsed.host_str().unwrap_or_default();
    let allowed = parsed.scheme() == "https"
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && (host == "www.roblox.com" || host == "roblox.com" || host == "luduvo.com");
    if !allowed {
        return Err(AppError::BlockedUrl);
    }
    luduvo::open_browser(parsed.as_str())
}

/// Joins a private server from its code.
#[tauri::command]
async fn luduvo_play_private(app: AppHandle, state: State<'_, AppState>, code: String, place_id: u64, title: String) -> Result<luduvo::Running> {
    luduvo_ready(&state)?;
    let link = state.luduvo.join_private(&code).await?;
    run_luduvo(&app, &state, &link, place_id, title)
}

#[tauri::command]
async fn luduvo_join_group(state: State<'_, AppState>, group_id: u64) -> Result<()> {
    state.luduvo.join_group(group_id).await
}

#[tauri::command]
async fn luduvo_servers(state: State<'_, AppState>, place_id: u64) -> Result<Vec<luduvo::Server>> {
    state.luduvo.servers(place_id).await
}

/// Joins one particular server of a game.
#[tauri::command]
async fn luduvo_play_server(app: AppHandle, state: State<'_, AppState>, server_id: String, place_id: u64, title: String) -> Result<luduvo::Running> {
    luduvo_ready(&state)?;
    let link = state.luduvo.join_server(&server_id).await?;
    run_luduvo(&app, &state, &link, place_id, title)
}

#[tauri::command]
async fn luduvo_store_categories(state: State<'_, AppState>) -> Result<Vec<luduvo::StoreCategory>> {
    state.luduvo.store_categories().await
}

#[derive(Serialize)]
struct StorePage {
    items: Vec<luduvo::StoreItem>,
    total: u64,
}

#[tauri::command]
async fn luduvo_store(state: State<'_, AppState>, query: String, asset_type: String, slot: String, sort: String, offset: u64) -> Result<StorePage> {
    let (items, total) = state.luduvo.store(&query, &asset_type, &slot, &sort, offset).await?;
    Ok(StorePage { items, total })
}

#[tauri::command]
async fn luduvo_store_item(state: State<'_, AppState>, item_id: u64) -> Result<luduvo::StoreItem> {
    state.luduvo.store_item(item_id).await
}

#[tauri::command]
async fn luduvo_rate_item(state: State<'_, AppState>, item_id: u64, value: i64) -> Result<luduvo::StoreItem> {
    state.luduvo.rate_item(item_id, value).await
}

#[tauri::command]
async fn luduvo_favorite_item(state: State<'_, AppState>, item_id: u64, on: bool) -> Result<()> {
    state.luduvo.favorite_item(item_id, on).await
}

/// Buys a store item. `agreed_price` is the price the person confirmed in Vodka's dialog.
#[tauri::command]
async fn luduvo_buy_item(state: State<'_, AppState>, item_id: u64, agreed_price: u64) -> Result<Option<i64>> {
    state.luduvo.buy_item(item_id, agreed_price).await?;
    state.luduvo.balance().await
}

#[tauri::command]
async fn luduvo_gift_item(state: State<'_, AppState>, item_id: u64, to_user: u64, agreed_price: u64, variant: Option<u64>) -> Result<Option<i64>> {
    state.luduvo.gift_item(item_id, to_user, agreed_price, variant).await?;
    state.luduvo.balance().await
}

#[tauri::command]
async fn luduvo_item_variants(state: State<'_, AppState>, item_id: u64) -> Result<Vec<luduvo::Variant>> {
    state.luduvo.item_variants(item_id).await
}

#[tauri::command]
async fn luduvo_answer_gift(state: State<'_, AppState>, gift_id: u64, accept: bool) -> Result<()> {
    state.luduvo.answer_gift(gift_id, accept).await
}

#[tauri::command]
async fn luduvo_add_friend(state: State<'_, AppState>, username: String) -> Result<()> {
    state.luduvo.add_friend(&username).await
}

#[tauri::command]
async fn luduvo_remove_friend(state: State<'_, AppState>, user_id: u64) -> Result<()> {
    state.luduvo.remove_friend(user_id).await
}

/// Your avatar picture and what you're wearing.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuduvoAvatar {
    picture_url: Option<String>,
    wearing: Vec<luduvo::OwnedItem>,
}

#[tauri::command]
async fn luduvo_avatar(state: State<'_, AppState>) -> Result<LuduvoAvatar> {
    let me = state.luduvo.me().await?;
    let wearing = state.luduvo.equipped().await?;
    let picture_url = state.luduvo.avatar_picture(me.id).await.ok().flatten();
    Ok(LuduvoAvatar { picture_url, wearing })
}

#[tauri::command]
async fn luduvo_set_wearing(state: State<'_, AppState>, items: Vec<luduvo::WearItem>) -> Result<LuduvoAvatar> {
    state.luduvo.set_equipped(&items).await?;
    let me = state.luduvo.me().await?;
    // The picture is redrawn by Luduvo after a change; ask for it after a short pause.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    Ok(LuduvoAvatar { picture_url: state.luduvo.avatar_picture(me.id).await.ok().flatten(), wearing: state.luduvo.equipped().await? })
}

#[tauri::command]
async fn luduvo_inventory(state: State<'_, AppState>, asset_type: String, slot: String, offset: u64) -> Result<Vec<luduvo::OwnedItem>> {
    state.luduvo.inventory(&asset_type, &slot, offset).await
}

#[tauri::command]
async fn luduvo_outfits(state: State<'_, AppState>) -> Result<Vec<luduvo::Outfit>> {
    state.luduvo.outfits().await
}

#[tauri::command]
async fn luduvo_wear_outfit(state: State<'_, AppState>, outfit_id: u64) -> Result<LuduvoAvatar> {
    state.luduvo.wear_outfit(outfit_id).await?;
    let me = state.luduvo.me().await?;
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    Ok(LuduvoAvatar { picture_url: state.luduvo.avatar_picture(me.id).await.ok().flatten(), wearing: state.luduvo.equipped().await? })
}

#[tauri::command]
async fn luduvo_save_outfit(state: State<'_, AppState>, name: String) -> Result<Vec<luduvo::Outfit>> {
    state.luduvo.save_outfit(&name).await?;
    state.luduvo.outfits().await
}

#[tauri::command]
async fn luduvo_conversations(state: State<'_, AppState>) -> Result<Vec<luduvo::Conversation>> {
    state.luduvo.conversations().await
}

#[tauri::command]
async fn luduvo_messages(state: State<'_, AppState>, conversation: u64, before_id: Option<u64>) -> Result<luduvo::MessagePage> {
    state.luduvo.messages(conversation, before_id).await
}

#[tauri::command]
async fn luduvo_messages_since(state: State<'_, AppState>, conversation: u64, after_id: u64) -> Result<Vec<luduvo::Message>> {
    state.luduvo.messages_since(conversation, after_id).await
}

#[tauri::command]
async fn luduvo_send_message(state: State<'_, AppState>, conversation: u64, body: String, reply_to: Option<u64>) -> Result<Option<luduvo::Message>> {
    state.luduvo.send_message(conversation, &body, reply_to).await
}

#[tauri::command]
async fn luduvo_start_chat(state: State<'_, AppState>, user_id: u64, body: String) -> Result<u64> {
    state.luduvo.start_chat(user_id, &body).await
}

#[tauri::command]
async fn luduvo_mark_read(state: State<'_, AppState>, conversation: u64, message_id: u64) -> Result<()> {
    state.luduvo.mark_read(conversation, message_id).await
}

#[tauri::command]
async fn luduvo_typing(state: State<'_, AppState>, conversation: u64) -> Result<()> {
    state.luduvo.typing(conversation).await
}

#[tauri::command]
async fn luduvo_rename_outfit(state: State<'_, AppState>, outfit_id: u64, name: String) -> Result<Vec<luduvo::Outfit>> {
    state.luduvo.rename_outfit(outfit_id, &name).await?;
    state.luduvo.outfits().await
}

#[tauri::command]
async fn luduvo_update_outfit(state: State<'_, AppState>, outfit_id: u64) -> Result<Vec<luduvo::Outfit>> {
    state.luduvo.update_outfit(outfit_id).await?;
    state.luduvo.outfits().await
}

#[tauri::command]
async fn luduvo_delete_outfit(state: State<'_, AppState>, outfit_id: u64) -> Result<Vec<luduvo::Outfit>> {
    state.luduvo.delete_outfit(outfit_id).await?;
    state.luduvo.outfits().await
}

/// A line from the window (an error, a failed page switch) written to Vodka's terminal output, so problems in the
/// installed app can be seen by running `vodka-launcher` from a terminal.
#[tauri::command]
fn ui_log(level: String, message: String) {
    let level: String = level.chars().filter(char::is_ascii_alphabetic).take(8).collect();
    let message: String = message.chars().filter(|c| !c.is_control() || *c == ' ').take(2000).collect();
    eprintln!("[ui {level}] {message}");
}

#[tauri::command]
async fn luduvo_profile(state: State<'_, AppState>, user_id: u64) -> Result<luduvo::Profile> {
    state.luduvo.profile(user_id).await
}

#[tauri::command]
async fn luduvo_user_friends(state: State<'_, AppState>, user_id: u64) -> Result<Vec<luduvo::Friend>> {
    state.luduvo.user_friends(user_id).await
}

#[tauri::command]
async fn luduvo_user_places(state: State<'_, AppState>, user_id: u64) -> Result<Vec<luduvo::Place>> {
    state.luduvo.user_places(user_id).await
}

#[tauri::command]
async fn luduvo_user_groups(state: State<'_, AppState>, user_id: u64) -> Result<Vec<luduvo::Group>> {
    state.luduvo.user_groups(user_id).await
}

#[tauri::command]
async fn luduvo_friends(state: State<'_, AppState>) -> Result<Vec<luduvo::Friend>> {
    state.luduvo.friends().await
}

#[tauri::command]
async fn luduvo_friend_requests(state: State<'_, AppState>) -> Result<Vec<luduvo::Friend>> {
    state.luduvo.friend_requests().await
}

#[tauri::command]
async fn luduvo_answer_request(state: State<'_, AppState>, user_id: u64, accept: bool) -> Result<()> {
    state.luduvo.answer_request(user_id, accept).await
}

#[tauri::command]
async fn luduvo_balance(state: State<'_, AppState>) -> Result<Option<i64>> {
    state.luduvo.balance().await
}

#[tauri::command]
fn luduvo_running(state: State<'_, AppState>) -> Option<luduvo::Running> {
    state.luduvo.running.lock().unwrap().clone()
}

#[tauri::command]
async fn luduvo_stop(state: State<'_, AppState>) -> Result<()> {
    let running = state.luduvo.running.lock().unwrap().clone();
    match running {
        // Closing can wait a few seconds for the game; not on the window's thread.
        Some(r) => blocking(move || luduvo::stop(r.pid)).await,
        None => Ok(()),
    }
}

#[tauri::command]
async fn luduvo_open_studio() -> Result<()> {
    luduvo::open_studio()
}

/// Every few seconds, writes down the games being played, Roblox and Luduvo, so their playtime adds up.
fn watch_playtime(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let Ok(dir) = config_dir(&app) else { continue };
            let state = app.state::<AppState>();
            let manager = state.instances.clone();
            let roblox = tokio::task::spawn_blocking(move || instances::list(&manager)).await.unwrap_or_default();
            let now = playtime::now_secs();
            for i in roblox.iter().filter(|i| i.phase == "playing") {
                let start = i.started_at_ms / 1000;
                state.playtime.note(&dir, "roblox", i.game.universe_id, &i.game.name, i.game.icon_url.as_deref(), start, now);
            }
            let luduvo = state.luduvo.running.lock().unwrap().clone();
            if let Some(r) = luduvo.filter(|r| r.stage == "playing") {
                state.playtime.note(&dir, "luduvo", r.place_id, &r.title, None, r.playing_since.unwrap_or(r.started_at), now);
            }
        }
    });
}

#[tauri::command]
async fn playtime_list(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<playtime::Played>> {
    let dir = config_dir(&app)?;
    Ok(state.playtime.list(&dir, playtime::now_secs()))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState {
            api: roblox_api::Client::new(),
            luduvo: luduvo::Client::new(),
            chat: chat::Client::new(),
            instances: SharedManager::default(),
            active: std::sync::Mutex::new(None),
            playtime: playtime::Store::default(),
        })
        .setup(|app| {
            watch_playtime(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            playtime_list,
            mocktail_status,
            begin_login,
            current_account,
            list_accounts,
            switch_account,
            remove_account,
            continue_playing,
            favorites,
            search_games,
            game_charts,
            launch_game,
            list_friends,
            list_friend_requests,
            answer_friend_request,
            join_friend,
            friend_location,
            list_servers,
            regroup,
            list_instances,
            refresh_instance_games,
            game_details,
            owned_servers,
            private_server_offer,
            roblox_group,
            user_profile,
            user_friends,
            user_favorites,
            user_games,
            user_groups,
            join_roblox_group,
            open_group_page,
            create_private_server,
            open_private_server_page,
            set_server_active,
            server_invite_link,
            set_server_friends,
            game_standing,
            set_favorite,
            set_vote,
            avatar,
            avatar_picture,
            avatar_wearing,
            avatar_inventory,
            avatar_set_items,
            avatar_set_accessories,
            avatar_save_outfit,
            catalog_search,
            robux_balance,
            item_offer,
            buy_item,
            headshots,
            wear_outfit,
            stop_instance,
            get_settings,
            set_flags,
            check_fflag,
            save_launch_options,
            rollback_client,
            chat_enabled,
            chat_start_verify,
            chat_finish_verify,
            chat_sync,
            chat_add_contact,
            chat_remove_contact,
            chat_block,
            chat_report,
            chat_send,
            chat_invite,
            party,
            chat_sign_out,
            chat_delete_account,
            luduvo_status,
            luduvo_account,
            luduvo_sign_in,
            luduvo_cancel_sign_in,
            luduvo_sign_out,
            luduvo_discover,
            luduvo_search,
            luduvo_recent,
            luduvo_play,
            luduvo_running,
            luduvo_join_friend,
            luduvo_details,
            luduvo_rating,
            luduvo_rate,
            luduvo_servers,
            luduvo_join_group,
            luduvo_play_private,
            open_external,
            luduvo_play_server,
            luduvo_store_categories,
            luduvo_store,
            luduvo_store_item,
            luduvo_rate_item,
            luduvo_favorite_item,
            luduvo_buy_item,
            luduvo_gift_item,
            luduvo_answer_gift,
            luduvo_item_variants,
            luduvo_add_friend,
            luduvo_remove_friend,
            luduvo_avatar,
            luduvo_set_wearing,
            luduvo_inventory,
            luduvo_outfits,
            luduvo_wear_outfit,
            luduvo_save_outfit,
            luduvo_delete_outfit,
            luduvo_rename_outfit,
            luduvo_conversations,
            luduvo_messages,
            luduvo_messages_since,
            luduvo_send_message,
            luduvo_start_chat,
            luduvo_mark_read,
            luduvo_typing,
            luduvo_update_outfit,
            ui_log,
            luduvo_profile,
            luduvo_user_friends,
            luduvo_user_places,
            luduvo_user_groups,
            luduvo_friends,
            luduvo_friend_requests,
            luduvo_answer_request,
            luduvo_balance,
            luduvo_stop,
            luduvo_open_studio
        ])
        .run(tauri::generate_context!())
        .expect("error while running Vodka Launcher");
}

#[cfg(test)]
mod tests {
    #[test]
    fn running_games_come_first_once() {
        let game = |universe_id, name: &str| Game { universe_id, place_id: universe_id * 10, name: name.into(), playing: None, icon_url: None };
        let games = running_first(vec![game(2, "now")], vec![game(1, "a"), game(2, "now (Roblox)"), game(3, "b")]);
        let names: Vec<&str> = games.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["now", "a", "b"]);
    }

    use super::*;

    fn game() -> Game {
        Game { universe_id: 1, place_id: 10, name: "G".into(), playing: None, icon_url: None }
    }

    #[test]
    fn each_window_keeps_its_own_active_account() {
        let acct = |id| SavedAccount { id, name: format!("u{id}"), display_name: format!("U{id}") };
        let saved = Settings { accounts: vec![acct(1), acct(2)], active_account: Some(1), ..Default::default() };
        // No choice yet: start with the remembered account.
        assert_eq!(pick_active(&saved, None).unwrap().id, 1);
        // This window chose account 2, whatever another window saved since.
        assert_eq!(pick_active(&saved, Some(2)).unwrap().id, 2);
        // Its choice was removed elsewhere: fall back instead of acting as nobody.
        assert_eq!(pick_active(&saved, Some(9)).unwrap().id, 1);
        assert!(pick_active(&Settings::default(), Some(2)).is_none());
    }

    #[test]
    fn purchase_keys_are_random_uuids() {
        let (a, b) = (purchase_key().unwrap(), purchase_key().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(a.as_bytes()[14], b'4');
        assert!(a.bytes().all(|c| c == b'-' || c.is_ascii_hexdigit()));
    }

    #[test]
    fn links_follow_the_chosen_server() {
        assert_eq!(link_for(&game(), None).unwrap(), "roblox://experiences/start?placeId=10");
        let server = Target::Server { place_id: 11, game_id: "0f0e-11".into() };
        assert_eq!(link_for(&game(), Some(&server)).unwrap(), "roblox://experiences/start?placeId=11&gameInstanceId=0f0e-11");
        let private = Target::Private { access_code: "3f2a_9c".into() };
        assert_eq!(link_for(&game(), Some(&private)).unwrap(), "roblox://experiences/start?placeId=10&accessCode=3f2a_9c");
    }

    #[test]
    fn ids_that_could_change_the_link_are_refused() {
        let server = Target::Server { place_id: 11, game_id: "x&placeId=666".into() };
        assert!(link_for(&game(), Some(&server)).is_err());
        let private = Target::Private { access_code: "a b".into() };
        assert!(link_for(&game(), Some(&private)).is_err());
    }

    #[test]
    fn targets_arrive_from_the_ui_in_camel_case() {
        let t: Target = serde_json::from_str(r#"{"kind":"server","placeId":5,"gameId":"ab-1"}"#).unwrap();
        assert!(matches!(t, Target::Server { place_id: 5, .. }));
        let t: Target = serde_json::from_str(r#"{"kind":"private","accessCode":"zz"}"#).unwrap();
        assert!(matches!(t, Target::Private { .. }));
    }
}
