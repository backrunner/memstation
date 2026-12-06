package memory

import (
	"context"

	"memstation/apps/server/internal/domain"
)

// hydrateAndFilterLiveSearch fuses post-rerank related-document hydration and
// live identity revalidation into a single repository read per generation so
// current reads avoid fetching every related node twice while preserving the
// fail-closed revalidation contract.
func (s *Service) hydrateAndFilterLiveSearch(ctx context.Context, user string, result *domain.SearchResult) error {
	if len(result.Memories) == 0 {
		return nil
	}
	groups := s.prepareRelatedHydrationGroups(ctx, memoryDocumentPointers(result.Memories))
	idsByGen := map[string]map[string]struct{}{}
	addID := func(gen, id string) {
		if id == "" {
			return
		}
		set := idsByGen[gen]
		if set == nil {
			set = map[string]struct{}{}
			idsByGen[gen] = set
		}
		set[id] = struct{}{}
	}
	for _, doc := range result.Memories {
		addID(doc.GenerationID, doc.NodeID)
		for _, related := range doc.Related {
			addID(doc.GenerationID, related.NodeID)
		}
	}
	for _, group := range groups {
		for nodeID := range group.relatedNodeIDs {
			addID(group.generationID, nodeID)
		}
	}

	live := map[string]domain.MemoryDocument{}
	for generation, set := range idsByGen {
		ids := make([]string, 0, len(set))
		for id := range set {
			ids = append(ids, id)
		}
		docs, err := s.repo.ListDocumentsByNodeIDsInGeneration(ctx, user, generation, ids)
		if err != nil {
			return err
		}
		for _, doc := range docs {
			live[doc.NodeID] = doc
		}
	}
	for _, group := range groups {
		applyHydratedRelatedDocuments(group.items, group.relatedBySeed, live)
	}
	applyLiveSearchFilter(result, live, false)
	return nil
}

// Revalidate all returned IDs after reranking. Provider output and cache entries
// cannot restore a revoked node or a source that changed while the model ran.
func (s *Service) filterLiveSearch(ctx context.Context, user string, result *domain.SearchResult, historical bool) error {
	groups := map[string][]string{}
	for _, doc := range result.Memories {
		groups[doc.GenerationID] = append(groups[doc.GenerationID], doc.NodeID)
		for _, related := range doc.Related {
			groups[doc.GenerationID] = append(groups[doc.GenerationID], related.NodeID)
		}
	}
	live := map[string]domain.MemoryDocument{}
	for generation, ids := range groups {
		docs, err := s.repo.ListDocumentsByNodeIDsInGeneration(ctx, user, generation, ids)
		if err != nil {
			return err
		}
		for _, doc := range docs {
			live[doc.NodeID] = doc
		}
	}
	applyLiveSearchFilter(result, live, historical)
	return nil
}

func applyLiveSearchFilter(result *domain.SearchResult, live map[string]domain.MemoryDocument, historical bool) {
	kept := make([]domain.MemoryDocument, 0, len(result.Memories))
	for _, doc := range result.Memories {
		current, ok := live[doc.NodeID]
		if !ok {
			continue
		}
		// Historical reads keep their temporal projection but still require a live
		// identity. Current reads reject a body corrected during the model call.
		if !historical && (doc.Content != current.Content || doc.Revision != current.Revision) {
			continue
		}
		related := []domain.RelatedMemory{}
		for _, edge := range doc.Related {
			if _, ok := live[edge.NodeID]; ok {
				related = append(related, edge)
			}
		}
		doc.Related = related
		kept = append(kept, doc)
	}
	result.Memories = kept
	result.Total = len(kept)
}
