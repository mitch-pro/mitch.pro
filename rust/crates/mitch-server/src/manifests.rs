//! Per-host PWA manifests — verbatim from server.js /manifest.json routes
//! (serialized with serde_json's preserve_order to match JS.stringify order).

pub fn rjuhsd_manifest() -> serde_json::Value {
    serde_json::json!({
        "name": "RJUHSD Hub",
        "short_name": "RJUHSD",
        "description": "The Roseville Joint Union High School District hub: bell schedules, news, and student tools.",
        "id": "/",
        "start_url": "/?utm_source=pwa",
        "scope": "/",
        "display": "standalone",
        "display_override": ["standalone", "minimal-ui"],
        "background_color": "#0c0809",
        "theme_color": "#0c0809",
        "orientation": "any",
        "categories": ["education", "productivity"],
        "icons": [
            { "src": "/rjuhsd-assets/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any" },
            { "src": "/rjuhsd-assets/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any" },
            { "src": "/rjuhsd-assets/maskable-512.png", "sizes": "512x512", "type": "image/png", "purpose": "maskable" }
        ],
        "shortcuts": [
            { "name": "Bell Schedule", "short_name": "Bells", "description": "Live RJUHSD bell schedules", "url": "/?utm_source=pwa-shortcut#schedule-panel", "icons": [{ "src": "/rjuhsd-assets/icon-192.png", "sizes": "192x192" }] },
            { "name": "Student Tools", "short_name": "Tools", "description": "Study timer, finals countdown, and more", "url": "/?utm_source=pwa-shortcut#tools", "icons": [{ "src": "/rjuhsd-assets/icon-192.png", "sizes": "192x192" }] }
        ]
    })
}
