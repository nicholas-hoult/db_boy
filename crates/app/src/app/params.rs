//! SQL 参数对话框：语句里写 `:name`，执行前弹窗填值，再代入后执行（纯逻辑在 sqlkit::params，已单测）。
//! 值按输入自动判断类型：数字 / true / false / null；想强制当文本就加单引号（`'007'`）。

use sqlkit::dml::Lit;
use sqlkit::params;

use super::*;

pub(super) struct ParamsState {
    pub names: Vec<String>,
    pub inputs: Vec<Entity<InputState>>,
    pub all: bool,
}

impl Shell {
    /// 收集这批语句里的参数名（按首次出现顺序，去重）。按方言扫：MySQL 的 `'it\'s :a'`、`# :a` 里不是参数
    pub(super) fn collect_params(d: sqlkit::Dialect, stmts: &[String]) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for s in stmts {
            for n in params::names_for(d, s) {
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        names
    }

    /// 弹出参数窗；输入框预填上次用过的值
    pub(super) fn open_params(&mut self, names: Vec<String>, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let inputs: Vec<Entity<InputState>> = names
            .iter()
            .map(|n| {
                let prev = self.param_memory.get(n).cloned().unwrap_or_default();
                let ph = tr(self.lang, "params.value");
                cx.new(|cx| {
                    let mut s = InputState::new(window, cx).placeholder(ph);
                    s.set_value(prev, window, cx);
                    s
                })
            })
            .collect();
        // 任何一个参数框里按回车就运行
        for i in &inputs {
            cx.subscribe_in(i, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_params(cx);
                }
            })
            .detach();
        }
        if let Some(f) = inputs.first() {
            f.update(cx, |s, cx| s.focus(window, cx));
        }
        self.modal = Modal::Params(Box::new(ParamsState { names, inputs, all }));
        cx.notify();
    }

    /// 确认：记住输入、解析成字面量，然后带着值重新走一遍执行
    pub(super) fn submit_params(&mut self, cx: &mut Context<Self>) {
        let Modal::Params(p) = std::mem::replace(&mut self.modal, Modal::None) else { return };
        let mut vals: HashMap<String, Lit> = HashMap::new();
        for (n, i) in p.names.iter().zip(&p.inputs) {
            let raw = i.read(cx).value().to_string();
            vals.insert(n.clone(), params::parse_value(&raw));
            self.param_memory.insert(n.clone(), raw);
        }
        self.params_ready = Some(vals);
        self.run(p.all, false, cx);
    }

    pub(super) fn render_params(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Params(p) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let rows: Vec<AnyElement> = p
            .names
            .iter()
            .zip(&p.inputs)
            .map(|(n, i)| {
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().w(px(120.)).flex_shrink_0().truncate().font_family(crate::theme::MONO).text_sm().text_color(theme.muted_foreground).child(format!(":{n}")))
                    .child(div().flex_1().child(Input::new(i)))
                    .into_any_element()
            })
            .collect();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("params.title")))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("params.hint")))
            .child(v_flex().gap_2().children(rows));
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Button::new("p-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })))
            .child(Button::new("p-run").primary().small().label(self.t("editor.run")).on_click(cx.listener(|this, _, _, cx| this.submit_params(cx))));
        Some(self.overlay_with_footer(window, cx, 480., body, footer).into_any_element())
    }
}
