package domain

import (
	"errors"
	"strings"
	"time"
)

type Protocol string

type Provider string

type Mode string

type MessageRole string

type ContentBlockType string

type MemoryType string

type StreamEventType string

const (
	ProtocolOpenAIChat      Protocol = "openai_chat_completions"
	ProtocolOpenAIResponses Protocol = "openai_responses"
	ProtocolAnthropic       Protocol = "anthropic_messages"
)

const (
	ProviderOpenAICompatible Provider = "openai_compatible"
	ProviderOpenAIResponses  Provider = "openai_responses"
	ProviderAnthropic        Provider = "anthropic"
	ProviderGemini           Provider = "gemini"
	ProviderCohere           Provider = "cohere"
	ProviderJina             Provider = "jina"
	ProviderOpenRouter       Provider = "openrouter"
	ProviderMLX              Provider = "mlx"
	ProviderRerankCompatible Provider = "rerank_compatible"
)

const (
	ModeTransparent Mode = "transparent"
	ModeInject      Mode = "inject"
)

const (
	RoleSystem    MessageRole = "system"
	RoleUser      MessageRole = "user"
	RoleAssistant MessageRole = "assistant"
	RoleTool      MessageRole = "tool"
)

const (
	ContentBlockText       ContentBlockType = "text"
	ContentBlockImage      ContentBlockType = "image"
	ContentBlockAudio      ContentBlockType = "audio"
	ContentBlockVideo      ContentBlockType = "video"
	ContentBlockFile       ContentBlockType = "file"
	ContentBlockToolUse    ContentBlockType = "tool_use"
	ContentBlockToolResult ContentBlockType = "tool_result"
	ContentBlockJSON       ContentBlockType = "json"
	ContentBlockUnknown    ContentBlockType = "unknown"
)

const (
	MemoryTypeSummary     MemoryType = "summary"
	MemoryTypeSegment     MemoryType = "segment"
	MemoryTypeImpression  MemoryType = "impression"
	MemoryTypeFact        MemoryType = "fact"
	MemoryTypeKeyMemory   MemoryType = "key_memory"
	MemoryTypeEvent       MemoryType = "event"
	MemoryTypeEpisode     MemoryType = "episode"
	MemoryTypeTask        MemoryType = "task"
	MemoryTypeProcedure   MemoryType = "procedure"
	MemoryTypeArtifact    MemoryType = "artifact"
	MemoryTypeEntity      MemoryType = "entity"
	MemoryTypeAgentAction MemoryType = "agent_action"
)

const (
	MemoryRelationDerivedFrom      = "derived_from"
	MemoryRelationMentionsEntity   = "mentions_entity"
	MemoryRelationUsedTool         = "used_tool"
	MemoryRelationProducedArtifact = "produced_artifact"
	MemoryRelationResultedIn       = "resulted_in"
	MemoryRelationDependsOn        = "depends_on"
	MemoryRelationSupports         = "supports"
	MemoryRelationContradicts      = "contradicts"
	MemoryRelationReplaces         = "replaces"
	MemoryRelationSupersedes       = "supersedes"
)

func IsGenericMemoryType(value MemoryType) bool {
	switch value {
	case MemoryTypeEpisode, MemoryTypeEvent,
		MemoryTypeTask,
		MemoryTypeProcedure,
		MemoryTypeArtifact,
		MemoryTypeEntity,
		MemoryTypeAgentAction:
		return true
	default:
		return false
	}
}

func IsSupportedMemoryType(value MemoryType) bool {
	switch value {
	case MemoryTypeSummary,
		MemoryTypeSegment,
		MemoryTypeImpression,
		MemoryTypeFact,
		MemoryTypeKeyMemory:
		return true
	default:
		return IsGenericMemoryType(value)
	}
}

func DefaultSearchMemoryTypes(includeSegments bool) []MemoryType {
	items := []MemoryType{
		MemoryTypeSummary,
		MemoryTypeImpression,
		MemoryTypeFact,
		MemoryTypeKeyMemory,
		MemoryTypeEvent,
		MemoryTypeEpisode,
		MemoryTypeTask,
		MemoryTypeProcedure,
		MemoryTypeArtifact,
		MemoryTypeEntity,
		MemoryTypeAgentAction,
	}
	if includeSegments {
		items = append([]MemoryType{MemoryTypeSummary, MemoryTypeSegment}, items[1:]...)
	}
	return items
}

func DefaultAdminMemoryTypes() []MemoryType {
	return []MemoryType{
		MemoryTypeSummary,
		MemoryTypeImpression,
		MemoryTypeFact,
		MemoryTypeEvent,
		MemoryTypeEpisode,
		MemoryTypeTask,
		MemoryTypeProcedure,
		MemoryTypeArtifact,
		MemoryTypeEntity,
		MemoryTypeAgentAction,
	}
}

const (
	StreamEventResponseStart StreamEventType = "response.start"
	StreamEventTextDelta     StreamEventType = "text.delta"
	StreamEventUsage         StreamEventType = "usage"
)

type ContentBlock struct {
	Type           ContentBlockType `json:"type"`
	MIMEType       string           `json:"mime_type,omitempty"`
	BlobID         string           `json:"blob_id,omitempty"`
	SourceURL      string           `json:"source_url,omitempty"`
	ProviderFileID string           `json:"provider_file_id,omitempty"`
	Filename       string           `json:"filename,omitempty"`
	SizeBytes      int64            `json:"size_bytes,omitempty"`
	SHA256         string           `json:"sha256,omitempty"`
	PageIndex      int              `json:"page_index,omitempty"`
	StartMS        int64            `json:"start_ms,omitempty"`
	EndMS          int64            `json:"end_ms,omitempty"`
	DurationMS     int64            `json:"duration_ms,omitempty"`
	Text           string           `json:"text,omitempty"`
	Raw            string           `json:"raw,omitempty"`
	Metadata       map[string]any   `json:"metadata,omitempty"`
}

type ToolDefinition struct {
	Name        string         `json:"name"`
	Description string         `json:"description,omitempty"`
	InputSchema map[string]any `json:"input_schema,omitempty"`
	ReadOnly    bool           `json:"read_only"`
}

type ToolCall struct {
	ID        string `json:"id"`
	Name      string `json:"name"`
	Arguments any    `json:"arguments,omitempty"`
}

type ToolResult struct {
	ToolCallID string `json:"tool_call_id"`
	Name       string `json:"name"`
	Output     any    `json:"output,omitempty"`
}

type UsageRecord struct {
	InputTokens  int `json:"input_tokens"`
	OutputTokens int `json:"output_tokens"`
	TotalTokens  int `json:"total_tokens"`
}

type UnifiedMessage struct {
	Source      *MessageSource `json:"source,omitempty"`
	Role        MessageRole    `json:"role"`
	Text        string         `json:"text,omitempty"`
	Blocks      []ContentBlock `json:"blocks,omitempty"`
	ToolCalls   []ToolCall     `json:"tool_calls,omitempty"`
	ToolResults []ToolResult   `json:"tool_results,omitempty"`
	Metadata    map[string]any `json:"metadata,omitempty"`
}

type UnifiedRequest struct {
	ExpectedConversationRevision *int64           `json:"-"`
	WorkspaceID                  string           `json:"-"`
	AgentID                      string           `json:"-"`
	RequestID                    string           `json:"request_id"`
	ConversationID               string           `json:"conversation_id,omitempty"`
	SessionID                    string           `json:"session_id,omitempty"`
	UserID                       string           `json:"user_id,omitempty"`
	Protocol                     Protocol         `json:"protocol"`
	Provider                     Provider         `json:"provider"`
	Mode                         Mode             `json:"mode"`
	Model                        string           `json:"model,omitempty"`
	MaxOutputTokens              int              `json:"max_output_tokens,omitempty"`
	ReasoningEffort              string           `json:"-"`
	Temperature                  *float64         `json:"-"`
	JSONOutput                   bool             `json:"-"`
	Stream                       bool             `json:"stream"`
	EndConversation              bool             `json:"end_conversation"`
	InjectContext                bool             `json:"inject_context"`
	InjectTools                  bool             `json:"inject_tools"`
	ToolWriteEnabled             bool             `json:"tool_write_enabled"`
	MaxInjectionTokens           int              `json:"max_injection_tokens,omitempty"`
	MemoryPersist                *bool            `json:"memory_persist,omitempty"`
	SourceRetain                 *bool            `json:"source_retain,omitempty"`
	Messages                     []UnifiedMessage `json:"messages,omitempty"`
	Tools                        []ToolDefinition `json:"tools,omitempty"`
	ProviderMetadata             map[string]any   `json:"provider_metadata,omitempty"`
	RequestMetadata              map[string]any   `json:"request_metadata,omitempty"`
	ReceivedAt                   time.Time        `json:"received_at"`
}

func (r UnifiedRequest) PersistMemoryEnabled() bool {
	return r.MemoryPersist == nil || *r.MemoryPersist
}

func (r UnifiedRequest) SourceRetainEnabled(defaultValue bool) bool {
	if r.SourceRetain == nil {
		return defaultValue
	}
	return *r.SourceRetain
}

type UnifiedResponse struct {
	FinishReason string         `json:"finish_reason,omitempty"`
	ResponseID   string         `json:"response_id"`
	Protocol     Protocol       `json:"protocol"`
	Provider     Provider       `json:"provider"`
	Model        string         `json:"model,omitempty"`
	Message      UnifiedMessage `json:"message"`
	Usage        UsageRecord    `json:"usage"`
	CreatedAt    time.Time      `json:"created_at"`
	Raw          map[string]any `json:"raw,omitempty"`
}

type StreamEvent struct {
	Type       StreamEventType `json:"type"`
	ResponseID string          `json:"response_id,omitempty"`
	Provider   Provider        `json:"provider,omitempty"`
	Model      string          `json:"model,omitempty"`
	Role       MessageRole     `json:"role,omitempty"`
	Delta      string          `json:"delta,omitempty"`
	Usage      UsageRecord     `json:"usage,omitempty"`
	CreatedAt  time.Time       `json:"created_at,omitempty"`
	Raw        map[string]any  `json:"raw,omitempty"`
}

type ModelCapability struct {
	InputModalities []string `json:"input_modalities"`
	ID              string   `json:"id"`
	Provider        Provider `json:"provider"`
	Role            string   `json:"role"`
	SupportsTools   bool     `json:"supports_tools"`
	SupportsStream  bool     `json:"supports_stream"`
}

func NormalizeProvider(value string) Provider {
	return Provider(strings.ToLower(strings.TrimSpace(value)))
}

func ParseProvider(value string) (Provider, bool) {
	provider := NormalizeProvider(value)
	switch provider {
	case ProviderOpenAICompatible, ProviderOpenAIResponses, ProviderAnthropic, ProviderGemini:
		return provider, true
	default:
		return "", false
	}
}

func LLMProviders() []Provider {
	return []Provider{
		ProviderOpenAICompatible,
		ProviderOpenAIResponses,
		ProviderAnthropic,
		ProviderGemini,
	}
}

func EmbeddingProviders() []Provider {
	return []Provider{
		ProviderOpenAICompatible,
		ProviderMLX,
	}
}

// RemoteEmbeddingProviders lists embedding providers configured via external
// HTTP endpoints and credentials in provider settings.
func RemoteEmbeddingProviders() []Provider {
	return []Provider{
		ProviderOpenAICompatible,
	}
}

// ParseEmbeddingModel parses an embedding model reference into provider and model ID.
// Bare model names without a recognized provider prefix default to openai_compatible.
func ParseEmbeddingModel(value string) (Provider, string, error) {
	value = strings.TrimSpace(value)
	if value == "" {
		return "", "", nil
	}
	if prefix, model, ok := strings.Cut(value, ":"); ok {
		p := NormalizeProvider(prefix)
		switch p {
		case ProviderOpenAICompatible, ProviderMLX:
			model = strings.TrimSpace(model)
			if model == "" {
				return "", "", errors.New("embedding model name is required")
			}
			return p, model, nil
		case ProviderOpenAIResponses, ProviderAnthropic, ProviderGemini, ProviderCohere, ProviderJina, ProviderOpenRouter, ProviderRerankCompatible:
			return "", "", errors.New("embedding model provider must use openai_compatible or mlx")
		}
	}
	return ProviderOpenAICompatible, value, nil
}

func RerankProviders() []Provider {
	return []Provider{
		ProviderCohere,
		ProviderJina,
		ProviderOpenRouter,
		ProviderMLX,
		ProviderRerankCompatible,
	}
}

// RemoteRerankProviders lists rerank providers configured via external HTTP
// endpoints and credentials in provider settings.
func RemoteRerankProviders() []Provider {
	return []Provider{
		ProviderCohere,
		ProviderJina,
		ProviderOpenRouter,
		ProviderRerankCompatible,
	}
}

// RerankAPIKeyOptional describes protocol authentication, not model capability.
func RerankAPIKeyOptional(provider Provider) bool {
	return provider == ProviderRerankCompatible || provider == ProviderMLX
}

func (b ContentBlock) TextProxy() string {
	if strings.TrimSpace(b.Text) != "" {
		return strings.TrimSpace(b.Text)
	}
	switch b.Type {
	case ContentBlockImage, ContentBlockAudio, ContentBlockVideo, ContentBlockFile:
		for _, key := range []string{"text", "ocr_text", "caption", "transcript", "summary", "excerpt"} {
			if value, ok := b.Metadata[key].(string); ok && strings.TrimSpace(value) != "" {
				return strings.TrimSpace(value)
			}
		}
		return ""
	case ContentBlockToolUse, ContentBlockToolResult, ContentBlockJSON, ContentBlockUnknown:
		return strings.TrimSpace(b.Raw)
	default:
		if strings.TrimSpace(b.Raw) != "" {
			return strings.TrimSpace(b.Raw)
		}
		if b.Metadata != nil {
			for _, key := range []string{"text", "ocr_text", "caption", "transcript", "summary", "excerpt"} {
				if value, ok := b.Metadata[key].(string); ok && strings.TrimSpace(value) != "" {
					return strings.TrimSpace(value)
				}
			}
		}
		return ""
	}
}

func (b ContentBlock) HasSource() bool {
	return strings.TrimSpace(b.BlobID) != "" || strings.TrimSpace(b.SourceURL) != "" || strings.TrimSpace(b.ProviderFileID) != ""
}

func (b ContentBlock) Modality() string {
	switch b.Type {
	case ContentBlockImage, ContentBlockAudio, ContentBlockVideo, ContentBlockFile:
		return string(b.Type)
	case ContentBlockText, ContentBlockJSON:
		return "text"
	default:
		return string(b.Type)
	}
}
