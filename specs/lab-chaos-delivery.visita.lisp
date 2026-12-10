(defvisita
  :name "lab-chaos-delivery"
  :target "lab"
  :claim "Under a seeded schedule of pod kills, network delay and fsync faults, every acked record reaches every sink: nothing is lost and at most a bounded number is delivered twice."
  :natural-state ((:namespace "default" :kinds ("namespaces") :selector "ensaio.pleme.io/run")
                  (:namespace "default" :kinds ("nodepools.karpenter.sh") :selector "ensaio.pleme.io/run")
                  (:namespace "default" :kinds ("nodes" "nodeclaims.karpenter.sh") :selector "lab.example/pool")
                  (:namespace "lab" :kinds ("resourcequotas" "networkpolicies.networking.k8s.io" "deployments.apps"
                                            "podchaos.chaos-mesh.org" "networkchaos.chaos-mesh.org" "iochaos.chaos-mesh.org"))
                  (:namespace "default" :kinds ("customresourcedefinitions") :selector "ensaio.pleme.io/run"))
  :fixtures ((:name "space" :effect create :cleanup own-inverse
              :action (:carve-namespace (:name "lab"
                       :quota ((:name "pods" :value "40") (:name "requests.cpu" :value "8"))
                       :annotations ((:key "chaos-mesh.org/inject" :value "enabled"))
                       :timeout "5m")))
             (:name "fence" :effect create :cleanup own-inverse :after ("space")
              :action (:fence (:namespace "lab" :egress (dns (:namespace "lab")) :ingress ((:namespace "lab")))))
             (:name "hardware" :effect create :cleanup own-inverse :after ("space")
              :action (:carve-nodepool (:name "lab-isolated"
                       :node-class (:group "karpenter.k8s.aws" :kind "EC2NodeClass" :name "lab-class")
                       :taint-key "lab.example/isolated" :taint-value "true"
                       :label-key "lab.example/pool" :label-value "lab-isolated"
                       :arch ("arm64") :capacity-types ("on-demand")
                       :instance-categories ("m") :instance-sizes ("xlarge")
                       :cpu-limit "16" :memory-limit "64Gi" :ttl "6h"
                       :warm-up (:namespace "lab" :image "registry.k8s.io/pause:3.9")
                       :timeout "15m")))
             (:name "engine" :effect create :cleanup own-inverse :after ("hardware")
              :action (:chaos-engine (:namespace "lab-chaos"
                       :chart "chaos-mesh" :repo "https://charts.chaos-mesh.org" :version "2.7.2"
                       :node-selector ((:key "lab.example/pool" :value "lab-isolated"))
                       :tolerations ((:key "lab.example/isolated" :value "true"))
                       :socket-path "/run/containerd/containerd.sock"
                       :timeout "10m")))
             (:name "workload" :effect create :cleanup own-inverse :after ("engine")
              :action (:apply-manifest (:namespace "lab" :await-available ("producer" "sink") :timeout "5m"
                       :yaml "
apiVersion: apps/v1
kind: Deployment
metadata: {name: producer}
spec:
  replicas: 1
  selector: {matchLabels: {app: producer}}
  template:
    metadata: {labels: {app: producer}}
    spec:
      nodeSelector: {lab.example/pool: lab-isolated}
      tolerations: [{key: lab.example/isolated, operator: Equal, value: 'true', effect: NoSchedule}]
      containers: [{name: producer, image: example.invalid/producer:1}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: sink}
spec:
  replicas: 2
  selector: {matchLabels: {app: sink}}
  template:
    metadata: {labels: {app: sink}}
    spec:
      nodeSelector: {lab.example/pool: lab-isolated}
      tolerations: [{key: lab.example/isolated, operator: Equal, value: 'true', effect: NoSchedule}]
      containers: [{name: sink, image: example.invalid/sink:1}]
")))
             (:name "kill-sink" :effect create :cleanup own-inverse :after ("engine")
              :action (:pod-chaos (:scope (:namespace "lab" :selector "app=sink" :mode one)
                       :action pod-kill :timeout "2m")))
             (:name "slow-sink" :effect create :cleanup own-inverse :after ("engine")
              :action (:network-chaos (:scope (:namespace "lab" :selector "app=sink" :mode all)
                       :fault (:delay (:latency "200ms" :jitter "50ms")) :timeout "2m")))
             (:name "fsync-fails" :effect create :cleanup own-inverse :after ("engine")
              :action (:io-chaos (:scope (:namespace "lab" :selector "app=sink" :mode one)
                       :volume-path "/data" :path "/data/**" :fault (:fault (:errno 5))
                       :methods ("fsync") :percent 50 :timeout "2m")))
             (:name "lose-producer" :effect mutate
              :cleanup (:transient (:reason "its Deployment replaces it"))
              :action (:delete-pod (:namespace "lab" :selector "app=producer" :pick one :seed 3 :timeout "2m"))))
  :assertions ((:id "delivered" :kind DeliveryLedger :target "sinks" :target-namespace "lab"
                :selector "app=producer" :container "producer"
                :command ("verify-ledger" "--json") :planted-gap "1/0/42" :max-duplicates 10))
  :steps ((:place "space") (:place "fence") (:place "hardware") (:place "engine") (:place "workload")
          (:phase "faults")
          (:schedule (:seed 7 :duration "20m" :interval ("45s" "120s") :hold ("30s" "90s")
                      :faults ("kill-sink" "slow-sink" "fsync-fails" "lose-producer") :max-concurrent 2))
          (:phase "drain")
          (:wait "2m")
          (:observe "delivered"))
  :settle "5m")
