use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzeRequest {
    pub id: String,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApiAnalyzeRequest {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeResponse {
    pub ttfb: f64,
    pub fully_loaded: f64,
    pub largest_contentful_paint: f64,
    pub first_contentful_paint: f64,
    pub cumulative_layout_shift: f64,
    pub transfer_size: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTime {
    pub timings: Option<Timings>,
    pub google_web_vitals: Option<GoogleWebVitals>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Timings {
    pub fully_loaded: Option<Metric>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleWebVitals {
    pub ttfb: Option<Metric>,
    pub largest_contentful_paint: Option<Metric>,
    pub first_contentful_paint: Option<Metric>,
    pub cumulative_layout_shift: Option<Metric>,
    pub total_blocking_time: Option<Metric>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageXray {
    pub transfer_size: Option<Metric>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Metric {
    pub median: f64,
}
