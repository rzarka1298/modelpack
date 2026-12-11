// Iris CPU inference runtime. The model and response program are image layers.
package main

import (
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strconv"
	"text/template"
)

type centroid struct {
	Label  string
	Center []float64
}

func run(args []string) error {
	if len(args) != 6 {
		return fmt.Errorf("expected model.json, response.tmpl and four measurements in cm")
	}
	weights, err := os.ReadFile(args[0])
	if err != nil {
		return err
	}
	var model []centroid
	if err := json.Unmarshal(weights, &model); err != nil {
		return err
	}
	var sample [4]float64
	for i, s := range args[2:] {
		x, err := strconv.ParseFloat(s, 64)
		if err != nil || math.IsNaN(x) || math.IsInf(x, 0) {
			return fmt.Errorf("invalid measurement %q", s)
		}
		sample[i] = x
	}
	label, best := "", math.Inf(1)
	for _, c := range model {
		if len(c.Center) != len(sample) || c.Label == "" {
			return fmt.Errorf("invalid centroid")
		}
		var distance float64
		for i, x := range sample {
			delta := x - c.Center[i]
			distance += delta * delta
		}
		if distance < best {
			label, best = c.Label, distance
		}
	}
	if label == "" {
		return fmt.Errorf("no finite nearest centroid")
	}
	response, err := template.ParseFiles(args[1])
	if err != nil {
		return err
	}
	return response.Execute(os.Stdout, struct{ Label string }{label})
}

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
