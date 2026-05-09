use ratatui::{
    widgets::{Block, Borders, List, ListItem, Paragraph, Table, Row, Cell, Clear},
    layout::{Layout, Constraint, Direction, Rect},
    style::{Color, Modifier, Style, Stylize},
    Frame,
};
use crate::tui::app::{App, Focus, ViewMode, InputMode};
use crate::core::{ProgressUpdate, config::{ImageScaleMode, ImageBackground}};

pub fn draw(f: &mut Frame, app: &mut App) {
    let theme_color = match app.config.theme_color.to_lowercase().as_str() { 
        "blue" => Color::Blue, 
        "green" => Color::Green, 
        "cyan" => Color::Cyan, 
        _ => Color::Yellow 
    };

    let main_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(f.area());

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(main_chunks[0]);

    // Render Status Bar
    draw_status_bar(f, app, main_chunks[1]);

    // Render based on ViewMode
    match app.view_mode {
        ViewMode::Explorer => draw_explorer(f, app, chunks, theme_color),
        _ => {
            // Placeholders for other modes
            f.render_widget(Paragraph::new("Mode not implemented yet").block(Block::default().borders(Borders::ALL)), chunks[0]);
        }
    }
}

fn draw_status_bar(f: &mut Frame, app: &App, area: Rect) {
    let status_bar = match (app.is_loading, &app.current_progress, &app.view_mode, &app.error_message) {
        (_, _, _, Some(err)) => format!(" ERROR: {}", err),
        (true, Some(ProgressUpdate::Running { current, total, message }), _, _) => 
            if *total > 0 { format!(" [{}/{}] {}", current, *total, message) } else { format!(" [{}] {}", current, message) },
        (true, Some(ProgressUpdate::Started(msg)), _, _) => format!(" {}", msg),
        (true, _, _, _) => " Processing... (Esc to cancel)".to_string(),
        (false, _, ViewMode::Explorer, _) if app.focus == Focus::Preview => {
            if app.preview_image.is_some() { " Image Preview | +/-: Zoom, Arrows: Pan, m: Mode, b: BG, Tab: Back, ?: Help ".to_string() }
            else { " Text Preview | Arrows: Scroll, Tab: Back, ?: Help ".to_string() }
        },
        (false, _, ViewMode::Explorer, _) => format!(" Explorer | {} | {} selected | s:Search, d:Dups, a:Actions, ?:Help, q:Quit", app.current_dir.display(), app.selected_paths.len()),
        _ => " Status Bar ".to_string(),
    };
    let status_style = if app.error_message.is_some() { 
        Style::default().bg(Color::Red).fg(Color::White) 
    } else { 
        Style::default().bg(Color::White).fg(Color::Black) 
    };
    f.render_widget(Paragraph::new(status_bar).style(status_style), area);
}

fn draw_explorer(f: &mut Frame, app: &mut App, chunks: std::rc::Rc<[Rect]>, theme_color: Color) {
    let rows: Vec<Row> = app.entries.iter().enumerate().map(|(_, e)| {
        let name = if app.config.show_dotdot && app.current_dir.parent().map(|p| p == e.path).unwrap_or(false) { "..".to_string() }
                   else if app.config.show_current && e.path == app.current_dir { ".".to_string() }
                   else { e.path.file_name().unwrap_or_default().to_string_lossy().to_string() };
        let icon = if e.is_dir { "📁" } else { "📄" };
        let mark = if app.selected_paths.contains(&e.path) { "[x] " } else { "" };
        let size = if e.is_dir { "-".to_string() } else { format_size(e.size) };
        let date = e.modified.map(|m| m.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        Row::new(vec![Cell::from(format!("{} {}{}", icon, mark, name)), Cell::from(size), Cell::from(date)])
    }).collect();

    let b = Block::default()
        .title(" Files ")
        .borders(Borders::ALL)
        .border_style(if app.focus == Focus::Explorer { Style::default().fg(theme_color) } else { Style::default() });

    f.render_stateful_widget(
        Table::new(rows, [Constraint::Percentage(55), Constraint::Percentage(15), Constraint::Percentage(30)])
            .header(Row::new(vec!["Name", "Size", "Modified"]).style(Style::default().add_modifier(Modifier::BOLD)))
            .row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
            .block(b), 
        chunks[0], 
        &mut app.table_state
    );

    // Preview area
    let preview_title = if let Some(ref p) = app.active_terminal { format!(" Terminal in {} ", p.display()) } else { " Preview ".to_string() };
    let pb = Block::default()
        .title(preview_title)
        .borders(Borders::ALL)
        .border_style(if app.focus == Focus::Preview || app.focus == Focus::Terminal { Style::default().fg(theme_color) } else { Style::default() });
    
    if let Some(img_protocol) = &app.preview_image {
        let inner = pb.inner(chunks[1]);
        f.render_widget(pb, chunks[1]);

        match app.image_background {
            ImageBackground::Gray => { f.render_widget(Block::default().bg(Color::Rgb(64, 64, 64)), inner); }
            ImageBackground::Checkerboard => {
                let mut checkerboard = Vec::new();
                for y in 0..inner.height {
                    let mut line = Vec::new();
                    for x in 0..inner.width {
                        let color = if ((inner.x + x) / 2 + (inner.y + y)) % 2 == 0 { Color::Rgb(100, 100, 100) } else { Color::Rgb(60, 60, 60) };
                        line.push(ratatui::text::Span::styled(" ", Style::default().bg(color)));
                    }
                    checkerboard.push(ratatui::text::Line::from(line));
                }
                f.render_widget(Paragraph::new(checkerboard), inner);
            }
            ImageBackground::None => {}
        }

        let zoom = app.preview_zoom;
        let (px, py) = app.preview_pan;
        let (iw, ih) = app.preview_image_dims;
        
        let mut target_area = inner;
        if iw > 0 && ih > 0 {
            match app.image_scale_mode {
                ImageScaleMode::FitAll => {}
                ImageScaleMode::FitWidth => {
                    let aspect = (ih as f32) / (iw as f32);
                    target_area.height = (target_area.width as f32 * aspect * 2.0) as u16;
                }
                ImageScaleMode::FitHeight => {
                    let aspect = (iw as f32) / (ih as f32);
                    target_area.width = (target_area.height as f32 * aspect * 0.5) as u16;
                }
                ImageScaleMode::ActualSize => {
                    target_area.width = (iw as f32 * 0.5) as u16;
                    target_area.height = ih as u16;
                }
            }
        }

        if zoom != 1.0 {
            target_area.width = (target_area.width as f32 * zoom) as u16;
            target_area.height = (target_area.height as f32 * zoom) as u16;
        }

        // Use i32 for viewport calculation
        let view_x = (inner.x as i32) + px;
        let view_y = (inner.y as i32) + py;
        
        // Centering if smaller
        let final_x = if target_area.width < inner.width { (inner.x as i32) + (inner.width as i32 - target_area.width as i32) / 2 } else { view_x };
        let final_y = if target_area.height < inner.height { (inner.y as i32) + (inner.height as i32 - target_area.height as i32) / 2 } else { view_y };

        let render_rect = Rect {
            x: final_x.max(0).min(u16::MAX as i32) as u16,
            y: final_y.max(0).min(u16::MAX as i32) as u16,
            width: target_area.width,
            height: target_area.height,
        };

        f.render_widget(ratatui_image::Image::new(img_protocol), render_rect);
    } else {
        f.render_widget(Paragraph::new(app.preview_content.as_str()).block(pb), chunks[1]);
    }
}

fn format_size(size: u64) -> String {
    if size < 1024 { format!("{} B", size) }
    else if size < 1024 * 1024 { format!("{:.1} KB", size as f64 / 1024.0) }
    else if size < 1024 * 1024 * 1024 { format!("{:.1} MB", size as f64 / (1024.0 * 1024.0)) }
    else { format!("{:.1} GB", size as f64 / (1024.0 * 1024.0 * 1024.0)) }
}
