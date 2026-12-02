use crate::AppState;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};
use tauri::{
    AppHandle, Emitter, Listener, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use tracing::error;

const TOAST_DURATION: Duration = Duration::from_millis(2200);

struct Toast {
    app: AppHandle,
    request_id: Option<u64>,
    kind: &'static str,
    title: &'static str,
}

enum Message {
    Show(Toast),
    Ready,
}

pub(crate) fn show_toast(app: &AppHandle, kind: &'static str, title: &'static str) {
    enqueue(app, None, kind, title);
}

pub(crate) fn show_translation_toast(
    app: &AppHandle,
    request_id: u64,
    kind: &'static str,
    title: &'static str,
) {
    enqueue(app, Some(request_id), kind, title);
}

fn enqueue(app: &AppHandle, request_id: Option<u64>, kind: &'static str, title: &'static str) {
    static QUEUE: OnceLock<mpsc::Sender<Message>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let ready = tx.clone();
        app.listen("toast-ready", move |_| {
            let _ = ready.send(Message::Ready);
        });
        std::thread::spawn(move || run(rx));
        tx
    });
    let _ = queue.send(Message::Show(Toast {
        app: app.clone(),
        request_id,
        kind,
        title,
    }));
}

// One worker owns the window and its current hide deadline. Displaying another
// toast replaces that deadline, including when the same request finishes.
fn run(rx: mpsc::Receiver<Message>) {
    let mut visible: Option<(Toast, WebviewWindow, Instant)> = None;
    loop {
        let message = if let Some((_, window, deadline)) = &visible {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = window.hide();
                    visible = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(message) => message,
                Err(_) => return,
            }
        };

        match message {
            Message::Show(toast) => {
                if let Some(window) = toast.display() {
                    visible = Some((toast, window, Instant::now() + TOAST_DURATION));
                }
            }
            Message::Ready => {
                // The page can finish registering its listener after the first
                // translation has already been superseded or completed.
                if let Some((toast, window, _)) = &visible {
                    if toast.is_current() {
                        toast.update(window);
                    }
                }
            }
        }
    }
}

impl Toast {
    fn is_current(&self) -> bool {
        self.request_id
            .is_none_or(|id| self.app.state::<AppState>().translations.is_current(id))
    }

    fn update(&self, window: &WebviewWindow) {
        let _ = window.emit(
            "update-toast",
            serde_json::json!({ "kind": self.kind, "title": self.title }),
        );
    }

    fn display(&self) -> Option<WebviewWindow> {
        const WIDTH: f64 = 200.0;
        const HEIGHT: f64 = 56.0;
        const MARGIN: f64 = 16.0;
        const TASKBAR_HEIGHT: f64 = 48.0;

        if !self.is_current() {
            return None;
        }

        let window = match self.app.get_webview_window("toast") {
            Some(window) => window,
            None => {
                // Titles come from static UI strings. Keep the initial state
                // available to the page before it can receive update events.
                let title = self.title.replace(' ', "%20");
                let url = format!("toast.html?kind={}&title={}", self.kind, title);
                match WebviewWindowBuilder::new(&self.app, "toast", WebviewUrl::App(url.into()))
                    .title("Toast")
                    .decorations(false)
                    .transparent(true)
                    .shadow(false)
                    .always_on_top(true)
                    .skip_taskbar(true)
                    .resizable(false)
                    .inner_size(WIDTH, HEIGHT)
                    .visible(false)
                    .build()
                {
                    Ok(window) => window,
                    Err(err) => {
                        error!(error = %err, "Failed to create toast window");
                        return None;
                    }
                }
            }
        };

        if let Some(monitor) = window.primary_monitor().ok().flatten() {
            let screen = monitor.size();
            let scale = monitor.scale_factor();
            let x = screen.width as f64 - (WIDTH + MARGIN) * scale;
            let y = screen.height as f64 - (HEIGHT + MARGIN + TASKBAR_HEIGHT) * scale;
            let _ = window.set_position(tauri::PhysicalPosition::new(x as i32, y as i32));
        }

        if !self.is_current() {
            return None;
        }
        self.update(&window);
        let _ = window.show();
        Some(window)
    }
}
