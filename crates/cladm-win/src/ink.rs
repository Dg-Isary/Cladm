//! Windows 内置手写识别（WinRT Ink）：笔画 → 汉字候选。
//!
//! 用途：点名「手写姓名」模式下，学生用鼠标（或触控笔）在板上写字，
//! 这里把笔画交给系统的手写识别引擎（`InkRecognizerContainer`），
//! 返回按置信度排好的候选字。**不联网、不自带模型**，用的是 Windows 自带组件。
//!
//! 注意：识别组件是可选功能（Windows 的「手写识别」）。机器上没装时
//! `GetRecognizers()` 为空 / `RecognizeAsync` 失败 —— 调用方要把原因显示出来，
//! 不能静默（否则学生只会看到"写了没反应"）。

use anyhow::{anyhow, Result};
use windows::Foundation::Point;
use windows_collections::IIterable;
use windows::UI::Input::Inking::{
    InkRecognitionTarget, InkRecognizerContainer, InkStrokeBuilder, InkStrokeContainer,
};

/// 一组笔画：每个笔画是一串 (x, y) 坐标点（同一坐标系，屏幕/画布像素都行）。
pub fn recognize(strokes: &[Vec<(f32, f32)>]) -> Result<Vec<String>> {
    if strokes.iter().all(|s| s.len() < 2) {
        return Err(anyhow!("没有可识别的笔画"));
    }

    let builder = InkStrokeBuilder::new().map_err(|e| anyhow!("手写引擎不可用: {e}"))?;
        let container = InkStrokeContainer::new().map_err(|e| anyhow!("手写引擎不可用: {e}"))?;

        for stroke in strokes {
            if stroke.len() < 2 {
                continue; // 单点/空笔画识别不了，跳过
            }
            let pts: Vec<Point> = stroke
                .iter()
                .map(|(x, y)| Point { X: *x, Y: *y })
                .collect();
            let iterable: IIterable<Point> = pts.into();
            let s = builder
                .CreateStroke(&iterable)
                .map_err(|e| anyhow!("构造笔画失败: {e}"))?;
            container
                .AddStroke(&s)
                .map_err(|e| anyhow!("添加笔画失败: {e}"))?;
        }

        let recognizer = InkRecognizerContainer::new().map_err(|e| anyhow!("手写识别不可用: {e}"))?;
        let recs = recognizer
            .GetRecognizers()
            .map_err(|e| anyhow!("读取手写识别组件失败: {e}"))?;
        if recs.Size().unwrap_or(0) == 0 {
            return Err(anyhow!(
                "本机没有安装手写识别组件（Windows 可选功能：手写识别）"
            ));
        }

        let op = recognizer
            .RecognizeAsync(&container, InkRecognitionTarget::All)
            .map_err(|e| anyhow!("启动识别失败: {e}"))?;
        // 等识别完成：AsyncStatus::Started 表示还在跑（一般几十毫秒）。
        for _ in 0..500 {
            match op.Status() {
                Ok(windows_future::AsyncStatus::Started) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(_) => break,
                Err(e) => return Err(anyhow!("读取识别状态失败: {e}")),
            }
        }
        let results = op
            .GetResults()
            .map_err(|e| anyhow!("识别失败: {e}"))?;

        let mut out: Vec<String> = Vec::new();
        for r in &results {
            if let Ok(cands) = r.GetTextCandidates() {
                for c in &cands {
                    let s = c.to_string();
                    if !s.is_empty() && !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
        }
        if out.is_empty() {
            return Err(anyhow!("没识别出内容，请重新书写（写大一点、一笔一画）"));
        }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_strokes_is_an_error_not_a_panic() {
        assert!(recognize(&[]).is_err());
        // 只有一个点（没有位移）也算无效
        assert!(recognize(&[vec![(1.0, 2.0)]]).is_err());
    }
}
