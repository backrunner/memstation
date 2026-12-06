package ports

import (
	"context"
	"io"
	"time"

	"memstation/apps/server/internal/domain"
)

type ProviderAdapter interface {
	Name() domain.Provider
	Complete(ctx context.Context, req domain.UnifiedRequest) (*domain.UnifiedResponse, error)
	Stream(ctx context.Context, req domain.UnifiedRequest, emit func(domain.StreamEvent) error) (*domain.UnifiedResponse, error)
}

type EmbeddingClient interface {
	Embed(ctx context.Context, input domain.EmbeddingInput) (domain.EmbeddingResult, error)
	EmbedBatch(ctx context.Context, inputs []domain.EmbeddingInput) ([]domain.EmbeddingResult, error)
}

type Reranker interface {
	Rerank(ctx context.Context, input domain.RerankInput) ([]domain.RerankResult, error)
}

// QueryPreparer is an optional capability implemented by local rerankers (e.g. MLX)
// to speculatively prefill query prefix KV caches while DB/entity recall runs.
type QueryPreparer interface {
	PrepareQuery(ctx context.Context, query string, models []string)
}

// CascadeReranker is an optional capability implemented when both Stage-1 and
// Stage-2 models reside on the same local runtime, collapsing two sequential
// HTTP round-trips into one single-call cascade.
type CascadeReranker interface {
	RerankCascade(ctx context.Context, input domain.RerankCascadeInput) (domain.RerankCascadeOutput, bool, error)
}

type VectorStore interface {
	Search(ctx context.Context, input domain.VectorSearchInput) ([]domain.VectorSearchResult, error)
	Upsert(ctx context.Context, input domain.VectorUpsertRequest) error
	UpsertBatch(ctx context.Context, inputs []domain.VectorUpsertRequest) error
	DeleteByNode(ctx context.Context, input domain.VectorDeleteRequest) error
	Health(ctx context.Context) error
	ReindexVersion(ctx context.Context, version int) error
}

type ConversationRepository interface {
	RequestFinalization(ctx context.Context, input domain.ConversationFinalization, outbox OutboxRepository) error
	PersistExchange(ctx context.Context, conversation domain.ConversationRecord) error
	GetConversation(ctx context.Context, userID, conversationID string) (domain.ConversationRecord, error)
	GetConversationInGeneration(ctx context.Context, userID, conversationID, generationID string) (domain.ConversationRecord, error)
	ListConversations(ctx context.Context, userID string) ([]domain.ConversationRecord, error)
	ListTimedOutConversations(ctx context.Context, before time.Time, limit int) ([]domain.ConversationRecord, error)
	ReplaceSegments(ctx context.Context, userID, conversationID string, segments []domain.ConversationSegment) error
	FinalizeConversation(ctx context.Context, input domain.ConversationFinalizeInput) error
	UpdateConversationState(ctx context.Context, input domain.ConversationStateUpdate) error
}

type MediaRepository interface {
	PutBlob(ctx context.Context, blob domain.BlobObject) error
	GetBlob(ctx context.Context, userID, blobID string) (domain.BlobObject, error)
	DeleteBlob(ctx context.Context, userID, blobID string, deletedAt time.Time) error
	MarkBlobForCleanup(ctx context.Context, userID, conversationID, blobID string) (bool, error)
	ReplaceMessageParts(ctx context.Context, userID, conversationID string, parts []domain.MessagePart) error
	ListMessageParts(ctx context.Context, userID, conversationID string) ([]domain.MessagePart, error)
	ReplacePartArtifacts(ctx context.Context, userID, conversationID string, artifacts []domain.MessagePartArtifact) error
	ListPartArtifacts(ctx context.Context, userID, conversationID string) ([]domain.MessagePartArtifact, error)
}

type BlobStore interface {
	Put(ctx context.Context, blob domain.BlobObject, body io.Reader) (domain.BlobObject, error)
	Open(ctx context.Context, blob domain.BlobObject) (io.ReadCloser, error)
	Delete(ctx context.Context, blob domain.BlobObject) error
}

type MemoryRepository interface {
	MatchEntityNames(ctx context.Context, userID, generationID, scope string, names []string) ([]domain.EntityNameMatch, error)
	RecallRelations(ctx context.Context, query domain.RelationQuery) ([]domain.MemoryRelation, error)
	SearchFactsAt(ctx context.Context, input domain.SearchInput) ([]domain.MemoryDocument, error)
	ListEntityAliases(ctx context.Context, userID, generationID string) ([]domain.EntityAlias, error)
	PutEntityAlias(ctx context.Context, alias domain.EntityAlias) (domain.EntityAlias, error)
	Search(ctx context.Context, input domain.SearchInput) (domain.SearchResult, error)
	StoreDocument(ctx context.Context, doc domain.MemoryDocument) error
	DeleteDocument(ctx context.Context, userID, id string, kind domain.MemoryType) error
	DeleteSegmentsByConversation(ctx context.Context, userID, conversationID string, keepIDs []string) ([]string, error)
	DeleteSegmentsByConversationInGeneration(ctx context.Context, userID, generationID, conversationID string, keepIDs []string) ([]string, error)
	GetDocument(ctx context.Context, userID, id string, kind domain.MemoryType) (domain.MemoryDocument, error)
	GetDocumentInGeneration(ctx context.Context, userID, generationID, id string, kind domain.MemoryType) (domain.MemoryDocument, error)
	ListDocuments(ctx context.Context, userID string, memoryTypes []domain.MemoryType, limit int) ([]domain.MemoryDocument, error)
	ListDocumentsInGeneration(ctx context.Context, userID, generationID string, memoryTypes []domain.MemoryType, limit int) ([]domain.MemoryDocument, error)
	ListDocumentsByNodeIDs(ctx context.Context, userID string, nodeIDs []string) ([]domain.MemoryDocument, error)
	ListDocumentsByNodeIDsInGeneration(ctx context.Context, userID, generationID string, nodeIDs []string) ([]domain.MemoryDocument, error)
	ListDocumentsByConversation(ctx context.Context, userID, conversationID string) ([]domain.MemoryDocument, error)
	ListDocumentsByConversationInGeneration(ctx context.Context, userID, generationID, conversationID string) ([]domain.MemoryDocument, error)
	ListConversationDocumentsInGeneration(ctx context.Context, userID, generationID, conversationID string, includeSegments bool) ([]domain.MemoryDocument, error)
	SearchKeywordMatches(ctx context.Context, userID, generationID, query string, limit int, allowedTypes ...domain.MemoryType) ([]domain.KeywordMatch, error)
	UpdateDocument(ctx context.Context, userID, id string, kind domain.MemoryType, content string) (domain.MemoryDocument, error)
	ListFactLineage(ctx context.Context, userID, generationID, factID string) (domain.FactLineage, error)
	ListFactLineageByKey(ctx context.Context, userID, generationID, factKey string) (domain.FactLineage, error)
	GetKeyMemory(ctx context.Context, userID, key string) (domain.KeyMemory, bool, error)
	GetKeyMemoryByID(ctx context.Context, userID, id string) (domain.KeyMemory, bool, error)
	CountKeyMemories(ctx context.Context, userID string) (int, error)
	ListKeyMemories(ctx context.Context, userID string, limit int) ([]domain.KeyMemory, error)
	SearchKeyMemories(ctx context.Context, input domain.KeyMemoryQuery) ([]domain.KeyMemory, error)
	UpsertKeyMemory(ctx context.Context, km domain.KeyMemory) error
	DeleteKeyMemory(ctx context.Context, userID, key string) error
	LinkDocuments(ctx context.Context, relation domain.MemoryRelation) error
	DeleteRelationsByTarget(ctx context.Context, userID, targetNodeID, relationType string) error
	ListRelations(ctx context.Context, userID, generationID string, nodeIDs []string, depth int) ([]domain.MemoryRelation, error)
	ReplaceEvidences(ctx context.Context, userID, nodeID string, evidences []domain.MemoryEvidence) error
	MergeEvidences(ctx context.Context, userID, nodeID string, evidences []domain.MemoryEvidence) error
	ListEvidences(ctx context.Context, userID, nodeID string) ([]domain.MemoryEvidence, error)
	ListEvidencesByNodeIDs(ctx context.Context, userID string, nodeIDs []string) ([]domain.MemoryEvidence, error)
}

type OutboxRepository interface {
	Enqueue(ctx context.Context, event domain.OutboxEvent) error
	Pending(ctx context.Context, limit int) ([]domain.OutboxEvent, error)
	MarkProcessed(ctx context.Context, id string) error
}

type TaskPublisher interface {
	Publish(ctx context.Context, task domain.TaskMessage) error
}

type MemoryEngine interface {
	Inject(ctx context.Context, req domain.UnifiedRequest) (domain.UnifiedRequest, domain.InjectionResult, error)
	Search(ctx context.Context, input domain.SearchInput) (domain.SearchResult, error)
}

type Encryptor interface {
	Encrypt(ctx context.Context, plaintext []byte) (string, error)
	Decrypt(ctx context.Context, ciphertext string) ([]byte, error)
}
