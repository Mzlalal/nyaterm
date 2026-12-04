use super::{settings_form_row, settings_form_section, settings_switch_with_enabled};
use crate::features::pages::settings::panel::SettingsPanel;
use gpui::{AnyElement, Context, IntoElement, SharedString, div, prelude::*};
use nyaterm_core::sync_schema::selection::CloudSyncCategory;
use nyaterm_ui::NyaButton;
use rust_i18n::t;

/// Resolves the display label for a sync category.
pub(super) fn label(category: CloudSyncCategory) -> SharedString {
    match category {
        CloudSyncCategory::Connections => t!("settings.syncCategoryConnections"),
        CloudSyncCategory::Proxies => t!("settings.syncCategoryProxies"),
        CloudSyncCategory::Tunnels => t!("settings.syncCategoryTunnels"),
        CloudSyncCategory::Commands => t!("settings.syncCategoryCommands"),
        CloudSyncCategory::Notes => t!("settings.syncCategoryNotes"),
        CloudSyncCategory::Themes => t!("settings.syncCategoryThemes"),
        CloudSyncCategory::Credentials => t!("settings.syncCategoryCredentials"),
        CloudSyncCategory::SshKeys => t!("settings.syncCategorySshKeys"),
        CloudSyncCategory::Totp => t!("settings.syncCategoryTotp"),
        CloudSyncCategory::AiConfiguration => t!("settings.syncCategoryAiConfiguration"),
        CloudSyncCategory::AiSecrets => t!("settings.syncCategoryAiSecrets"),
        CloudSyncCategory::Keybindings => t!("settings.syncCategoryKeybindings"),
        CloudSyncCategory::ActivityLayout => t!("settings.syncCategoryActivityLayout"),
    }
    .into()
}

impl SettingsPanel {
    /// Render category choices and the Gist-specific connection and authentication preset.
    pub(super) fn cloud_sync_selection_section(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.theme_palette();
        let mut rows = div().flex().flex_col().gap_3();
        if self.cloud_sync.settings().provider == "github_gist" {
            rows = rows.child(div().text_sm().child(t!("settings.syncGistRestoreHint")));
            rows = rows.child(
                NyaButton::new(
                    "gist-connections-authentication",
                    t!("settings.gistConnectionsAuthentication"),
                )
                .form_control()
                .disabled(!enabled)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.with_app(cx, |app, cx| {
                        app.select_gist_connections_and_authentication(cx)
                    });
                })),
            );
        }
        for category in CloudSyncCategory::ALL
            .into_iter()
            .filter(|category| *category != CloudSyncCategory::Notes)
        {
            rows = rows.child(settings_form_row(
                palette,
                label(category),
                None,
                settings_switch_with_enabled(
                    palette,
                    format!("sync-category-{}", category.key()),
                    self.cloud_sync.settings().selection.enabled(category),
                    enabled,
                    cx.listener(move |this, _, _, cx| {
                        this.with_app(cx, |app, cx| app.toggle_cloud_sync_category(category, cx));
                    }),
                ),
            ));
        }
        settings_form_section(
            palette,
            Some(t!("settings.syncSelectionTitle")),
            Some(t!("settings.syncSelectionDescription")),
            rows,
        )
        .into_any_element()
    }
}
