#[derive(Clone, Copy, PartialEq)]
pub(crate) enum PluginMessage {
    ClearBuffer,
    SaveClip,
    UpdateBufferSize
}
