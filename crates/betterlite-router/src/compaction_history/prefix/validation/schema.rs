use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};

use self::shapes::{
    ActionField, ActionListField, Breakpoint, Caller, ClickButton, FileBlock, ImageBlock,
    ImageContent, MessageStatus, OutputFileBlock,
};

pub mod shapes;

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub struct Object(pub IndexMap<String, Json>);

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

macro_rules! records {
    ($( $name:ident { $( $(#[$field_meta:meta])* $field:ident: $ty:ty ),* $(,)? } )*) => {
        $(
            #[derive(Deserialize, Serialize)]
            pub struct $name {
                $( $(#[$field_meta])* pub $field: $ty, )*
            }
        )*
    };
}

macro_rules! unit_enums {
    ($( $name:ident { $( $variant:ident ),* $(,)? } )*) => {
        $(
            #[derive(Deserialize, Serialize)]
            #[serde(rename_all = "snake_case")]
            pub enum $name {
                $( $variant, )*
            }
        )*
    };
}

macro_rules! tags {
    ($( enum $name:ident { $( $tag:literal => $variant:ident ( $payload:ty ) ),* $(,)? } )*) => {
        $(
            #[derive(Deserialize, Serialize)]
            #[serde(tag = "type")]
            pub enum $name {
                $( #[serde(rename = $tag)] $variant(Box<$payload>), )*
            }
        )*
    };
}

macro_rules! input_item {
    ($( $tag:literal => $variant:ident ( $payload:ty ) ),* $(,)?) => {
        #[derive(Deserialize, Serialize)]
        #[serde(tag = "type")]
        pub enum InputItem {
            $( #[serde(rename = $tag)] $variant(Box<$payload>), )*
            #[serde(other)]
            Unknown,
        }
    };
}

records! {
    EasyMsg { content: MessageContent, role: EasyRole, #[serde(skip_serializing_if = "Option::is_none")] phase: Option<Phase> }
    OutputMsg { id: String, content: Vec<OutputBlock>, role: OutputRole, status: MessageStatus, #[serde(skip_serializing_if = "Option::is_none")] phase: Option<Phase> }
    FnCall { arguments: String, call_id: String, name: String, caller: Option<Caller>, #[serde(default)] status: MessageStatus, #[serde(default, skip_serializing_if = "String::is_empty")] namespace: String }
    CustomCall { call_id: String, input: String, name: String, caller: Option<Caller> }
    FnOutput { call_id: String, output: FunctionOutput, caller: Option<Caller>, status: Option<MessageStatus> }
    CustomOut { call_id: String, output: CustomOutput, caller: Option<Caller> }
    ComputerCall { call_id: String, id: String, pending_safety_checks: Vec<SafetyCheck>, status: MessageStatus, #[serde(default)] action: ActionField, #[serde(default)] actions: ActionListField }
    SafetyCheck { id: String }
    ComputerOutput { call_id: String, output: Screenshot }
    FileSearch { id: String, queries: Vec<String>, status: FileSearchStatus }
    WebSearch { id: String, action: WebAction, status: WebStatus }
    ToolSearchCall { arguments: Json }
    ToolSearchOutput { tools: Vec<ToolParam> }
    AdditionalTools { role: DeveloperRole, tools: Vec<ToolParam> }
    ReasoningItem { id: String, summary: Vec<SummaryBlock>, #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")] content: Option<Vec<ReasoningBlock>>, #[serde(default, skip_serializing_if = "Option::is_none")] encrypted_content: Option<String>, #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")] status: Option<MessageStatus> }
    CompactionItem { encrypted_content: String }
    ImageCall { id: String, result: Nullable<String>, status: ImageStatus }
    CodeCall { code: Nullable<String>, container_id: String, id: String, outputs: Nullable<Vec<CodeOutput>>, status: CodeStatus }
    LocalShell { action: LocalShellAction, call_id: String, id: String, status: ShellStatus }
    LocalOut { id: String, output: String }
    ShellCallItem { action: ShellAction, call_id: String, caller: Option<Caller> }
    ShellAction { commands: Vec<String> }
    ShellOutputItem { call_id: String, output: Vec<ShellContent>, caller: Option<Caller> }
    ShellContent { outcome: ShellOutcome, stderr: String, stdout: String }
    ApplyCall { call_id: String, operation: PatchOp, status: PatchStatus, caller: Option<Caller> }
    ApplyOut { call_id: String, status: PatchOutputStatus, caller: Option<Caller> }
    McpList { id: String, server_label: String, tools: Vec<McpTool> }
    McpTool { input_schema: Json, name: String }
    McpRequest { arguments: String, id: String, name: String, server_label: String }
    McpResponse { approval_request_id: String, approve: bool }
    McpCallItem { arguments: String, id: String, name: String, server_label: String }
    ItemRef { id: String }
    ProgramItem { call_id: String, code: String, fingerprint: String, id: String }
    ProgramOutputItem { call_id: String, id: String, result: String, status: ProgramStatus }
    TextBlock { text: String, #[serde(default)] prompt_cache_breakpoint: Breakpoint }
    ToolTextBlock { text: String, prompt_cache_breakpoint: Option<Breakpoint> }
    SummaryTextBlock { text: String }
    ReasoningTextBlock { text: String }
    ClickAction { button: ClickButton, keys: Option<Vec<String>>, x: i64, y: i64 }
    DoubleClickAction { keys: Nullable<Vec<String>>, x: i64, y: i64 }
    DragAction { keys: Option<Vec<String>>, path: Vec<DragPath> }
    DragPath { x: i64, y: i64 }
    KeypressAction { keys: Vec<String> }
    MoveAction { keys: Option<Vec<String>>, x: i64, y: i64 }
    ScrollAction { keys: Option<Vec<String>>, scroll_x: i64, scroll_y: i64, x: i64, y: i64 }
    TypeAction { text: String }
    CallerProgram { caller_id: String }
    OutputText { annotations: Vec<Annotation>, text: String }
    RefusalText { refusal: String }
    FileCitation { file_id: String, filename: String, index: i64 }
    UrlCitation { end_index: i64, start_index: i64, title: String, url: String }
    ContainerCitation { container_id: String, end_index: i64, file_id: String, filename: String, start_index: i64 }
    FilePath { file_id: String, index: i64 }
    FindPage { pattern: String, url: String }
    LogsBlock { logs: String }
    ImageUrl { url: String }
    DiffPath { diff: String, path: String }
    PathOnly { path: String }
    ExitCode { exit_code: i64 }
    LocalShellExec { command: Vec<String>, env: IndexMap<String, String> }
    FnTool { name: String, parameters: Nullable<Object>, strict: Nullable<bool> }
    SearchTool { vector_store_ids: Vec<String> }
    PreviewComputer { display_height: i64, display_width: i64, environment: PreviewEnv }
    McpToolDef { server_label: String }
    NameTool { name: String }
    NamespaceDef { description: String, name: String, tools: Vec<NamespaceMember> }
    CodeInterpreterDef { container: Container }
}

unit_enums! {
    EasyRole { User, Assistant, System, Developer }
    Phase { Commentary, FinalAnswer }
    OutputRole { Assistant }
    DeveloperRole { Developer }
    FileSearchStatus { InProgress, Searching, Completed, Incomplete, Failed }
    WebStatus { InProgress, Searching, Completed, Failed }
    ImageStatus { InProgress, Completed, Generating, Failed }
    CodeStatus { InProgress, Completed, Incomplete, Interpreting, Failed }
    ShellStatus { InProgress, Completed, Incomplete }
    PatchStatus { InProgress, Completed }
    PatchOutputStatus { Completed, Failed }
    ProgramStatus { Completed, Incomplete }
    PreviewEnv { Windows, Mac, Linux, Ubuntu, Browser }
}

tags! {
    enum InputBlock { "input_text" => Text(TextBlock), "input_image" => Image(ImageBlock), "input_file" => File(FileBlock) }
    enum ToolOutputBlock { "input_text" => Text(ToolTextBlock), "input_image" => Image(ImageContent), "input_file" => File(OutputFileBlock) }
    enum CustomBlock { "input_text" => Text(TextBlock), "input_image" => Image(ImageBlock), "input_file" => File(FileBlock) }
    enum OutputBlock { "output_text" => Text(OutputText), "refusal" => Refusal(RefusalText) }
    enum Annotation { "file_citation" => FileCitation(FileCitation), "url_citation" => UrlCitation(UrlCitation), "container_file_citation" => ContainerCitation(ContainerCitation), "file_path" => FilePath(FilePath) }
    enum Screenshot { "computer_screenshot" => Computer(Object) }
    enum WebAction { "search" => Search(Object), "open_page" => OpenPage(Object), "find_in_page" => Find(FindPage) }
    enum SummaryBlock { "summary_text" => SummaryText(SummaryTextBlock) }
    enum ReasoningBlock { "reasoning_text" => Text(ReasoningTextBlock) }
    enum ComputerAction { "click" => Click(ClickAction), "double_click" => DoubleClick(DoubleClickAction), "drag" => Drag(DragAction), "keypress" => Keypress(KeypressAction), "move" => Move(MoveAction), "screenshot" => Screenshot(Object), "scroll" => Scroll(ScrollAction), "type" => Type(TypeAction), "wait" => Wait(Object) }
    enum CodeOutput { "logs" => Logs(LogsBlock), "image" => Image(ImageUrl) }
    enum PatchOp { "create_file" => Create(DiffPath), "delete_file" => Delete(PathOnly), "update_file" => Update(DiffPath) }
    enum ShellOutcome { "timeout" => Timeout(Object), "exit" => Exit(ExitCode) }
    enum LocalShellAction { "exec" => Exec(LocalShellExec) }
    enum AutoContainer { "auto" => Auto(Object) }
    enum NamespaceMember { "function" => Function(NameTool), "custom" => Custom(NameTool) }
    enum ToolParam { "function" => Function(FnTool), "file_search" => FileSearch(SearchTool), "computer" => Computer(Object), "computer_use_preview" => ComputerPreview(PreviewComputer), "web_search" => WebSearch(Object), "web_search_2025_08_26" => WebSearchV2(Object), "mcp" => Mcp(McpToolDef), "code_interpreter" => CodeInterpreter(CodeInterpreterDef), "programmatic_tool_calling" => Programmatic(Object), "image_generation" => ImageGeneration(Object), "local_shell" => LocalShell(Object), "shell" => Shell(Object), "custom" => Custom(NameTool), "namespace" => Namespace(NamespaceDef), "tool_search" => ToolSearch(Object), "web_search_preview" => WebPreview(Object), "web_search_preview_2025_03_11" => WebPreviewV2(Object), "apply_patch" => ApplyPatch(Object) }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum Nullable<T> {
    Value(Box<T>),
    Null(Box<()>),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<InputBlock>),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum FunctionOutput {
    Text(String),
    Blocks(Vec<ToolOutputBlock>),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum CustomOutput {
    Text(String),
    Blocks(Vec<CustomBlock>),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum Container {
    Id(Box<String>),
    Auto(Box<AutoContainer>),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum MessageItem {
    Easy(Box<EasyMsg>),
    Output(Box<OutputMsg>),
}

input_item! {
    "message" => Message(MessageItem),
    "function_call" => FunctionCall(FnCall),
    "custom_tool_call" => CustomToolCall(CustomCall),
    "function_call_output" => FunctionCallOutput(FnOutput),
    "custom_tool_call_output" => CustomToolCallOutput(CustomOut),
    "computer_call" => ComputerCall(ComputerCall),
    "computer_call_output" => ComputerCallOutput(ComputerOutput),
    "file_search_call" => FileSearchCall(FileSearch),
    "web_search_call" => WebSearchCall(WebSearch),
    "tool_search_call" => ToolSearchCall(ToolSearchCall),
    "tool_search_output" => ToolSearchOutput(ToolSearchOutput),
    "additional_tools" => AdditionalTools(AdditionalTools),
    "reasoning" => Reasoning(ReasoningItem),
    "compaction" => Compaction(CompactionItem),
    "image_generation_call" => ImageGenerationCall(ImageCall),
    "code_interpreter_call" => CodeInterpreterCall(CodeCall),
    "local_shell_call" => LocalShellCall(LocalShell),
    "local_shell_call_output" => LocalShellCallOutput(LocalOut),
    "shell_call" => ShellCall(ShellCallItem),
    "shell_call_output" => ShellCallOutput(ShellOutputItem),
    "apply_patch_call" => ApplyPatchCall(ApplyCall),
    "apply_patch_call_output" => ApplyPatchCallOutput(ApplyOut),
    "mcp_list_tools" => McpListTools(McpList),
    "mcp_approval_request" => McpApprovalRequest(McpRequest),
    "mcp_approval_response" => McpApprovalResponse(McpResponse),
    "mcp_call" => McpCall(McpCallItem),
    "compaction_trigger" => CompactionTrigger(Object),
    "item_reference" => ItemReference(ItemRef),
    "program" => Program(ProgramItem),
    "program_output" => ProgramOutput(ProgramOutputItem),
}
